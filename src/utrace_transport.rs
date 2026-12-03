//! Single-pass streaming UTrace packet transport and resumable per-thread framer.
//!
//! Packets from different threads interleave in `.utrace` captures and events
//! can span packet boundaries on a thread. [`PacketStreamDecoder`] decodes
//! packets in one forward pass using bounded per-thread carry-over buffers
//! ([`StreamBuffer::DiscardTail`]), never materializing complete per-thread
//! streams in memory or on disk.

use std::collections::BTreeMap;

use crate::Reader;
use crate::utrace::{
    EventTypeInfo, PacketSummary, ThreadPacketSummary, TraceError, TraceErrorKind, TraceHeader,
    decode_new_event, read_header,
};
use crate::utrace_dispatch::{SerialDispatchHint, SerialDispatchPreparation, TraceSerial};
use crate::utrace_framing::{
    NormalEventLayout, decode_known_scope_cycle, parse_protocol5_normal_event,
};
use crate::utrace_streams::StreamBuffer;

/// One framed normal-thread (`thread_id > 1`) event yielded while streaming.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StreamedNormalEvent<'a> {
    pub(crate) thread_id: u16,
    pub(crate) uid: u16,
    /// Byte offset of the event header in this thread's decoded stream.
    pub(crate) stream_offset: usize,
    /// Byte offset of `data` in this thread's decoded stream.
    pub(crate) data_start: usize,
    /// Main event payload plus raw aux chain (matching `DispatchedNormalEventView::data`).
    pub(crate) data: &'a [u8],
    /// Complete raw event bytes including header and aux chain.
    pub(crate) raw_event: &'a [u8],
    pub(crate) serial: Option<TraceSerial>,
    pub(crate) scope_cycle: Option<u64>,
    /// End offset of the main payload relative to `stream_offset`.
    pub(crate) main_data_end: usize,
}

/// Result returned when [`stream_trace`] finishes a complete capture.
pub(crate) struct StreamedTransport {
    pub(crate) header: TraceHeader,
    pub(crate) summary: PacketSummary,
    pub(crate) events: Vec<EventTypeInfo>,
    /// Retained raw bytes for important streams (`thread_id <= 1`), populated
    /// only when `retain_important` was requested.
    pub(crate) important_streams: BTreeMap<u16, Vec<u8>>,
    pub(crate) serial_hint: SerialDispatchHint,
}

/// Streaming consumer driven by [`stream_trace`].
pub(crate) trait PacketEventSink {
    /// Called once as soon as the capture header is parsed.
    fn on_header(&mut self, _header: &TraceHeader, _header_bytes: &[u8]) -> Result<(), TraceError> {
        Ok(())
    }

    /// Return `false` to skip decompressing and framing packets for `thread_id`
    /// (`thread_id > 1`). Important streams (`<= 1`) are always decoded.
    fn wants_thread(&self, _thread_id: u16) -> bool {
        true
    }

    /// Called when thread 0/1 declares a new event type (`uid == 0`).
    fn on_new_event(&mut self, _event: &EventTypeInfo) -> Result<(), TraceError> {
        Ok(())
    }

    /// Called for every non-declaration event on thread 0/1.
    fn on_important_event(
        &mut self,
        _thread_id: u16,
        _uid: u16,
        _stream_offset: usize,
        _data: &[u8],
        _registry: &BTreeMap<u16, EventTypeInfo>,
    ) -> Result<(), TraceError> {
        Ok(())
    }

    /// Called for every complete event on normal threads (`thread_id > 1`).
    fn on_normal_event(
        &mut self,
        _event: StreamedNormalEvent<'_>,
        _registry: &BTreeMap<u16, EventTypeInfo>,
    ) -> Result<(), TraceError> {
        Ok(())
    }
}

/// Options controlling [`stream_trace`].
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StreamTraceOptions {
    /// Optional cap on total decoded per-thread stream bytes (`None` = unlimited).
    pub(crate) max_decoded_bytes: Option<u64>,
    /// Retain raw bytes of important streams (`thread_id <= 1`, typically a few KiB).
    pub(crate) retain_important: bool,
}

/// Stream a complete `.utrace` byte slice in one forward pass with bounded
/// per-thread carry-over buffers, never retaining normal-thread streams.
pub(crate) fn stream_trace(
    source: &[u8],
    options: StreamTraceOptions,
    sink: &mut dyn PacketEventSink,
) -> Result<StreamedTransport, TraceError> {
    let mut reader = Reader::new(source);
    let header = read_header(&mut reader)?;
    let header_len = usize::try_from(header.packet_stream_offset).unwrap();
    sink.on_header(&header, &source[..header_len])?;

    let mut summary = PacketSummary::default();
    let mut threads = BTreeMap::<u16, ThreadPacketSummary>::new();
    let mut buffers = BTreeMap::<u16, StreamBuffer>::new();
    let mut important_streams = BTreeMap::<u16, Vec<u8>>::new();
    let mut important_cursors = BTreeMap::<u16, usize>::new();
    let mut normal_cursors = BTreeMap::<u16, usize>::new();
    let mut registry = BTreeMap::<u16, EventTypeInfo>::new();
    let mut normal_layouts = Vec::<Option<NormalEventLayout>>::new();
    let mut scope_cycles = BTreeMap::<u16, Vec<u64>>::new();
    let mut serial_prep = SerialDispatchPreparation::new();
    let mut lz4_scratch = Vec::<u8>::new();
    let mut decoded_stream_bytes = 0_u64;

    while reader.remaining() > 0 {
        let packet_offset = reader.tell();
        let packet_size = reader.read_u16("Packet.PacketSize")?;
        let thread_word = reader.read_u16("Packet.ThreadId")?;
        if packet_size < 4 {
            return Err(TraceError::new(
                TraceErrorKind::MalformedData,
                packet_offset,
                "Packet.PacketSize",
                format!("packet size {packet_size} is smaller than FTidPacketBase"),
            ));
        }

        let thread_id = thread_word & 0x3fff;
        let encoded = (thread_word & 0x8000) != 0;
        summary.count += 1;
        summary.raw_bytes += u64::from(packet_size);

        if thread_id == 0x3fff {
            if packet_size != 4 {
                return Err(TraceError::new(
                    TraceErrorKind::MalformedData,
                    packet_offset,
                    "Packet.Sync",
                    format!("sync packet size must be 4, got {packet_size}"),
                ));
            }
            summary.sync_count += 1;
            continue;
        }

        let (decoded_len, compressed_opt) = if encoded {
            if packet_size < 6 {
                return Err(TraceError::new(
                    TraceErrorKind::MalformedData,
                    packet_offset,
                    "Packet.DecodedSize",
                    format!("encoded packet size {packet_size} is smaller than FTidPacketEncoded"),
                ));
            }
            let decoded_size = usize::from(reader.read_u16("Packet.DecodedSize")?);
            let compressed_size = usize::from(packet_size - 6);
            let compressed = reader.read_bytes(compressed_size, "Packet.CompressedData")?;
            (decoded_size, Some((compressed, compressed_size)))
        } else {
            let payload_size = usize::from(packet_size - 4);
            let payload = reader.read_bytes(payload_size, "Packet.Data")?;
            (payload_size, Some((payload, 0)))
        };

        let next_total = decoded_stream_bytes
            .checked_add(u64::try_from(decoded_len).unwrap())
            .ok_or_else(|| {
                TraceError::new(
                    TraceErrorKind::ResourceLimit,
                    packet_offset,
                    "Packet.Data",
                    "decoded stream byte count overflow",
                )
            })?;
        if let Some(limit) = options.max_decoded_bytes
            && next_total > limit
        {
            return Err(TraceError::new(
                TraceErrorKind::ResourceLimit,
                packet_offset,
                "Packet.Data",
                format!("decoded streams exceed {limit} bytes"),
            ));
        }
        decoded_stream_bytes = next_total;

        let thread = threads.entry(thread_id).or_insert(ThreadPacketSummary {
            thread_id,
            ..ThreadPacketSummary::default()
        });
        thread.packet_count += 1;
        thread.raw_bytes += u64::from(packet_size);
        thread.decoded_bytes += u64::try_from(decoded_len).unwrap();
        summary.decoded_bytes += u64::try_from(decoded_len).unwrap();
        if encoded {
            let compressed_size = usize::from(packet_size - 6);
            summary.compressed_payload_bytes += u64::try_from(compressed_size).unwrap();
            summary.compressed_decoded_bytes += u64::try_from(decoded_len).unwrap();
            thread.compressed_payload_bytes += u64::try_from(compressed_size).unwrap();
            thread.compressed_decoded_bytes += u64::try_from(decoded_len).unwrap();
        }

        if thread_id > 1 && !sink.wants_thread(thread_id) {
            continue;
        }

        let (payload_bytes, _) = compressed_opt.expect("payload slice read above");
        let buffer = buffers
            .entry(thread_id)
            .or_insert_with(StreamBuffer::new_discard_tail);
        if encoded {
            if thread_id <= 1 && options.retain_important {
                lz4_scratch.clear();
                crate::utrace::decompress_lz4_into_stream(
                    &mut lz4_scratch,
                    payload_bytes,
                    decoded_len,
                    packet_offset,
                )?;
                important_streams
                    .entry(thread_id)
                    .or_default()
                    .extend_from_slice(&lz4_scratch);
                buffer.append_slice(&lz4_scratch, packet_offset)?;
            } else {
                buffer.append_lz4(payload_bytes, decoded_len, packet_offset, &mut lz4_scratch)?;
            }
        } else {
            if thread_id <= 1 && options.retain_important {
                important_streams
                    .entry(thread_id)
                    .or_default()
                    .extend_from_slice(payload_bytes);
            }
            buffer.append_slice(payload_bytes, packet_offset)?;
        }

        if header.protocol < 5 {
            continue;
        }

        if thread_id <= 1 {
            let prev_reg_len = registry.len();
            drain_important(
                thread_id,
                header.protocol,
                &mut buffers,
                &mut important_cursors,
                &mut registry,
                &mut normal_layouts,
                sink,
            )?;
            if registry.len() > prev_reg_len {
                let pending_threads = buffers
                    .keys()
                    .copied()
                    .filter(|&tid| tid > 1)
                    .collect::<Vec<_>>();
                for tid in pending_threads {
                    drain_normal(
                        tid,
                        &mut buffers,
                        &mut normal_cursors,
                        &registry,
                        &normal_layouts,
                        &mut scope_cycles,
                        &mut serial_prep,
                        sink,
                    )?;
                }
            }
        } else {
            drain_normal(
                thread_id,
                &mut buffers,
                &mut normal_cursors,
                &registry,
                &normal_layouts,
                &mut scope_cycles,
                &mut serial_prep,
                sink,
            )?;
        }
    }

    summary.threads = threads.into_values().collect();
    summary.thread_count = summary.threads.len();
    let serial_hint = serial_prep.finish()?;
    Ok(StreamedTransport {
        header,
        summary,
        events: registry.into_values().collect(),
        important_streams,
        serial_hint,
    })
}

fn drain_important(
    thread_id: u16,
    protocol: u8,
    buffers: &mut BTreeMap<u16, StreamBuffer>,
    cursors: &mut BTreeMap<u16, usize>,
    registry: &mut BTreeMap<u16, EventTypeInfo>,
    normal_layouts: &mut Vec<Option<NormalEventLayout>>,
    sink: &mut dyn PacketEventSink,
) -> Result<(), TraceError> {
    let start_cursor = *cursors.get(&thread_id).unwrap_or(&0);
    let mut cursor = start_cursor;
    {
        let stream = buffers.get(&thread_id).expect("important buffer exists");
        let unread = stream.unconsumed(start_cursor);
        while unread.len().saturating_sub(cursor - start_cursor) >= 4 {
            let rel = cursor - start_cursor;
            let event_offset = cursor;
            let uid = u16::from_le_bytes([unread[rel], unread[rel + 1]]);
            let size = usize::from(u16::from_le_bytes([unread[rel + 2], unread[rel + 3]]));
            let Some(event_end) = event_offset
                .checked_add(4)
                .and_then(|start| start.checked_add(size))
            else {
                return Err(TraceError::new(
                    TraceErrorKind::ResourceLimit,
                    u64::try_from(event_offset).unwrap(),
                    "Events.Size",
                    "important event end overflow",
                ));
            };
            let rel_end = rel + 4 + size;
            if rel_end > unread.len() {
                break;
            }
            let data = &unread[rel + 4..rel_end];
            if uid == 0 {
                let declaration =
                    decode_new_event(data, protocol, u64::try_from(event_offset + 4).unwrap())?;
                let uid_idx = usize::from(declaration.uid);
                if normal_layouts.len() <= uid_idx {
                    normal_layouts.resize(uid_idx + 1, None);
                }
                normal_layouts[uid_idx] = Some(NormalEventLayout::from(&declaration));
                sink.on_new_event(&declaration)?;
                registry.insert(declaration.uid, declaration);
            } else {
                sink.on_important_event(thread_id, uid, event_offset, data, registry)?;
            }
            cursor = event_end;
        }
    }
    cursors.insert(thread_id, cursor);
    if let Some(stream) = buffers.get_mut(&thread_id) {
        stream.advance_cursor(cursor);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn drain_normal(
    thread_id: u16,
    buffers: &mut BTreeMap<u16, StreamBuffer>,
    cursors: &mut BTreeMap<u16, usize>,
    registry: &BTreeMap<u16, EventTypeInfo>,
    normal_layouts: &[Option<NormalEventLayout>],
    scope_cycles: &mut BTreeMap<u16, Vec<u64>>,
    serial_prep: &mut SerialDispatchPreparation,
    sink: &mut dyn PacketEventSink,
) -> Result<(), TraceError> {
    let start_cursor = *cursors.get(&thread_id).unwrap_or(&0);
    let mut cursor = start_cursor;
    {
        let Some(stream) = buffers.get(&thread_id) else {
            return Ok(());
        };
        let unread = stream.unconsumed(start_cursor);
        loop {
            let rel = cursor - start_cursor;
            if rel >= unread.len() {
                break;
            }
            let slice = &unread[rel..];
            let mut reader = Reader::new(slice);
            let parsed = match parse_protocol5_normal_event(&mut reader, normal_layouts) {
                Ok(event) => event,
                Err(_) => break,
            };
            let mut total_end = parsed.total_end;
            if parsed.has_aux {
                let mut aux_chain = 0_u32;
                let mut complete = false;
                loop {
                    aux_chain = aux_chain.saturating_add(1);
                    if aux_chain > 64_000 {
                        return Err(TraceError::new(
                            TraceErrorKind::ResourceLimit,
                            u64::try_from(cursor).unwrap_or(u64::MAX),
                            "Events.Aux",
                            "aux event chain exceeded 64000 events",
                        ));
                    }
                    let Ok(aux) = parse_protocol5_normal_event(&mut reader, normal_layouts) else {
                        break;
                    };
                    total_end = aux.total_end;
                    if aux.uid == 3 {
                        complete = true;
                        break;
                    }
                }
                if !complete {
                    break;
                }
            }

            let main_data = &slice[parsed.data_start..parsed.data_end];
            match parsed.uid {
                6 | 8 => {
                    if let Some(cycle) = decode_known_scope_cycle(parsed.uid, main_data) {
                        scope_cycles.entry(thread_id).or_default().push(cycle);
                    }
                }
                7 | 9 => {
                    if let Some(stack) = scope_cycles.get_mut(&thread_id) {
                        stack.pop();
                    }
                }
                _ => {}
            }
            let scope_cycle = (parsed.uid >= 16)
                .then(|| {
                    scope_cycles
                        .get(&thread_id)
                        .and_then(|stack| stack.last().copied())
                })
                .flatten();
            serial_prep.note(parsed.serial);

            let view = StreamedNormalEvent {
                thread_id,
                uid: parsed.uid,
                stream_offset: cursor + parsed.offset,
                data_start: cursor + parsed.data_start,
                data: &slice[parsed.data_start..total_end],
                raw_event: &slice[..total_end],
                serial: parsed.serial.map(TraceSerial::from_raw),
                scope_cycle,
                main_data_end: parsed.data_end,
            };
            sink.on_normal_event(view, registry)?;
            cursor += total_end;
        }
    }
    cursors.insert(thread_id, cursor);
    if let Some(stream) = buffers.get_mut(&thread_id) {
        stream.advance_cursor(cursor);
    }
    Ok(())
}
