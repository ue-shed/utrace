//! Byte-level output for slices: Protocol 5 normal-event framing, compact
//! serial renumbering, and the TidPacketSync packet layer.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::ops::Range;

use serde::Serialize;

use crate::Reader;
use crate::utrace::{TraceError, TraceErrorKind};

/// Raw byte of the `AuxData` known event (uid 1, one-byte form).
const AUX_DATA_RAW_UID: u32 = 2;
/// Raw byte of the `AuxDataTerminal` known event (uid 3, one-byte form).
pub(super) const AUX_TERMINAL_RAW: u8 = 6;
/// Largest aux payload written in one block. The wire allows 19 bits; smaller
/// blocks mirror Unreal's fragmenting writer and keep packets event-aligned.
const MAX_AUX_BLOCK: usize = 4096;
/// Decoded payload target per packet, close to Unreal's per-thread buffers.
const PACKET_PAYLOAD_TARGET: usize = 8 * 1024;
/// Hard ceiling: packet sizes are u16 and include the 4 or 6 byte header.
const PACKET_PAYLOAD_MAX: usize = u16::MAX as usize - 6;
const IMPORTANT_HEADER_BYTES: usize = 4;

/// Packet payload encoding for the written slice.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PacketCompression {
    /// Plain packets. Largest on disk, but compresses best with gzip or zstd.
    #[default]
    None,
    /// LZ4 block-compressed packets, as Unreal writes them.
    Lz4,
}

pub(super) fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(((value & 0x7f) as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Copy a normal event header, replacing its 24-bit serial when present.
pub(super) fn push_event_header(out: &mut Vec<u8>, header: &[u8], serial: Option<u32>) {
    match serial {
        Some(serial) => {
            let uid_len = header.len().saturating_sub(3);
            out.extend_from_slice(&header[..uid_len]);
            out.extend_from_slice(&serial.to_le_bytes()[..3]);
        }
        None => out.extend_from_slice(header),
    }
}

/// Append one aux field as one or more `AuxData` blocks.
pub(super) fn push_aux_field(out: &mut Vec<u8>, field_index: u8, payload: &[u8]) {
    for block in payload.chunks(MAX_AUX_BLOCK) {
        let size = u32::try_from(block.len()).expect("aux block is bounded");
        let pack = AUX_DATA_RAW_UID | (u32::from(field_index & 0x1f) << 8) | (size << 13);
        out.extend_from_slice(&pack.to_le_bytes());
        out.extend_from_slice(block);
    }
}

/// Kept synced events, renumbered to a gapless serial sequence.
///
/// Pass one numbers every synced event in the order the dispatcher visits it;
/// a kept event's new serial is its rank among the kept ordinals. Ranking by
/// raw serial would not do: captures whose serials wrap the 24-bit space more
/// than once are not dispatched in modular-distance order.
pub(super) struct SerialRenumbering {
    visited: u32,
    bits: Vec<u64>,
    prefix: Vec<u32>,
    /// Source serial per ordinal (populated only in streaming mode).
    #[cfg(not(target_arch = "wasm32"))]
    raw_serials: Vec<u32>,
    /// Explicit `ordinal -> new_serial` map when frozen out of dispatch order.
    #[cfg(not(target_arch = "wasm32"))]
    remapped: Option<rustc_hash::FxHashMap<u32, u32>>,
}

impl SerialRenumbering {
    pub(super) fn new() -> Self {
        Self {
            visited: 0,
            bits: Vec::new(),
            prefix: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            raw_serials: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            remapped: None,
        }
    }

    /// Dispatch ordinal for the next synced event the dispatcher visits.
    pub(super) fn next_ordinal(&mut self) -> u32 {
        let ordinal = self.visited;
        self.visited = self.visited.saturating_add(1);
        ordinal
    }

    /// Record a synced event's raw 24-bit serial in streaming mode.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn next_ordinal_with_raw(&mut self, raw_serial: u32) -> u32 {
        let ordinal = self.next_ordinal();
        self.raw_serials.push(raw_serial);
        ordinal
    }

    pub(super) fn keep(&mut self, ordinal: u32) {
        let word = usize::try_from(ordinal / 64).unwrap();
        if word >= self.bits.len() {
            self.bits.resize(word + 1, 0);
        }
        self.bits[word] |= 1 << (ordinal % 64);
    }

    pub(super) fn freeze(&mut self) {
        let mut running = 0_u32;
        self.prefix = self
            .bits
            .iter()
            .map(|word| {
                let start = running;
                running += word.count_ones();
                start
            })
            .collect();
    }

    /// Assign sequential new serials to kept synced events ordered by their
    /// unwrapped distance from `origin`.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn freeze_by_origin(&mut self, origin: Option<crate::utrace_dispatch::TraceSerial>) {
        let mut kept = Vec::new();
        for (word_index, &word) in self.bits.iter().enumerate() {
            let mut w = word;
            while w != 0 {
                let bit = w.trailing_zeros();
                let ordinal = (word_index as u32) * 64 + bit;
                let raw = self.raw_serials[ordinal as usize];
                let dist = match origin {
                    Some(origin) => {
                        crate::utrace_dispatch::TraceSerial::from_raw(raw).distance_from(origin)
                    }
                    None => raw,
                };
                kept.push((dist, ordinal));
                w &= w - 1;
            }
        }
        kept.sort_unstable();
        let mut remapped =
            rustc_hash::FxHashMap::with_capacity_and_hasher(kept.len(), Default::default());
        for (new_serial, (_, ordinal)) in kept.into_iter().enumerate() {
            remapped.insert(ordinal, u32::try_from(new_serial).unwrap());
        }
        self.raw_serials.clear();
        self.raw_serials.shrink_to_fit();
        self.remapped = Some(remapped);
    }

    /// New serial for a kept event; `None` if it was never marked kept.
    pub(super) fn renumber(&self, ordinal: u32) -> Option<u32> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(remapped) = self.remapped.as_ref() {
            return remapped.get(&ordinal).copied();
        }
        let index = usize::try_from(ordinal / 64).unwrap();
        let word = *self.bits.get(index)?;
        let bit = 1_u64 << (ordinal % 64);
        if word & bit == 0 {
            return None;
        }
        Some(self.prefix[index] + (word & (bit - 1)).count_ones())
    }
}

/// One rewritten thread stream with the event-aligned places it may be cut.
#[derive(Default)]
pub(super) struct ThreadOutput {
    pub(super) bytes: Vec<u8>,
    /// `(byte offset, ordering key)` of each top-level unit, ascending.
    pub(super) units: Vec<(usize, u32)>,
}

impl ThreadOutput {
    pub(super) fn begin_unit(&mut self, key: u32) {
        self.units.push((self.bytes.len(), key));
    }

    /// Append `other` after this output, keeping its unit boundaries.
    pub(super) fn append(&mut self, other: Self) {
        let shift = self.bytes.len();
        self.units.extend(
            other
                .units
                .into_iter()
                .map(|(offset, key)| (offset + shift, key)),
        );
        self.bytes.extend_from_slice(&other.bytes);
    }

    /// Group units into packet payload ranges, each tagged with the ordering
    /// key of its first unit. Oversized units are split at the hard limit.
    fn packets(&self) -> Vec<(u32, Range<usize>)> {
        let mut packets = Vec::new();
        let mut index = 0;
        while index < self.units.len() {
            let (start, key) = self.units[index];
            let mut end = self.unit_end(index);
            index += 1;
            while index < self.units.len() {
                let next_end = self.unit_end(index);
                if next_end - start > PACKET_PAYLOAD_TARGET {
                    break;
                }
                end = next_end;
                index += 1;
            }
            let mut cursor = start;
            while cursor < end {
                let piece_end = end.min(cursor + PACKET_PAYLOAD_MAX);
                packets.push((key, cursor..piece_end));
                cursor = piece_end;
            }
        }
        packets
    }

    fn unit_end(&self, index: usize) -> usize {
        self.units
            .get(index + 1)
            .map_or(self.bytes.len(), |(offset, _)| *offset)
    }
}

/// Split an important stream (`u16 uid, u16 size, data`) at event boundaries.
fn important_packets(stream: &[u8]) -> Result<Vec<Range<usize>>, TraceError> {
    let mut reader = Reader::new(stream);
    let mut packets = Vec::new();
    let mut packet_start = 0_usize;
    while reader.remaining() > 0 {
        let event_start = usize::try_from(reader.tell()).unwrap();
        if reader.remaining() < IMPORTANT_HEADER_BYTES as u64 {
            return Err(TraceError::new(
                TraceErrorKind::MalformedData,
                reader.tell(),
                "Events.ImportantHeader",
                "truncated important event header",
            ));
        }
        let _uid = reader.read_u16("Events.Uid")?;
        let size = reader.read_u16("Events.Size")?;
        reader.skip(u64::from(size), "Events.Data")?;
        let event_end = usize::try_from(reader.tell()).unwrap();
        if event_end - packet_start > PACKET_PAYLOAD_TARGET && event_start > packet_start {
            packets.push(packet_start..event_start);
            packet_start = event_start;
        }
    }
    let end = stream.len();
    let mut cursor = packet_start;
    while cursor < end {
        let piece_end = end.min(cursor + PACKET_PAYLOAD_MAX);
        packets.push(cursor..piece_end);
        cursor = piece_end;
    }
    Ok(packets)
}

/// Decoded bytes written per output category, before packet framing.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct SliceByteBreakdown {
    /// Magic, metadata blob and version bytes copied from the source.
    pub header: u64,
    /// Important streams (event declarations, specs, thread info) kept whole.
    pub definitions: u64,
    /// CPU scope batches, CPU metadata and `Cpu.*` named events.
    pub cpu: u64,
    /// GPU profiler events.
    pub gpu: u64,
    /// Every other normal event, including scope wrappers.
    pub other: u64,
    /// Packet headers and sync packets.
    pub packet_framing: u64,
    /// Bytes saved by LZ4 packet compression (zero when uncompressed).
    pub compression_savings: u64,
}

pub(super) struct PacketWriter {
    out: Vec<u8>,
    compression: PacketCompression,
    scratch: Vec<u8>,
    framing: u64,
    savings: u64,
}

impl PacketWriter {
    pub(super) fn new(header: &[u8], compression: PacketCompression) -> Self {
        Self {
            out: header.to_vec(),
            compression,
            scratch: Vec::new(),
            framing: 0,
            savings: 0,
        }
    }

    fn write_packet(&mut self, thread_id: u16, payload: &[u8]) {
        debug_assert!(payload.len() <= PACKET_PAYLOAD_MAX);
        if self.compression == PacketCompression::Lz4 {
            let max = lz4_flex::block::get_maximum_output_size(payload.len());
            self.scratch.resize(max, 0);
            if let Ok(size) = lz4_flex::block::compress_into(payload, &mut self.scratch) {
                if size + 2 < payload.len() {
                    let packet_size = u16::try_from(size + 6).expect("bounded packet");
                    self.out.extend_from_slice(&packet_size.to_le_bytes());
                    self.out
                        .extend_from_slice(&(thread_id | 0x8000).to_le_bytes());
                    let decoded = u16::try_from(payload.len()).expect("bounded packet");
                    self.out.extend_from_slice(&decoded.to_le_bytes());
                    self.out.extend_from_slice(&self.scratch[..size]);
                    self.framing += 6;
                    self.savings += u64::try_from(payload.len() - size).unwrap();
                    return;
                }
            }
        }
        let packet_size = u16::try_from(payload.len() + 4).expect("bounded packet");
        self.out.extend_from_slice(&packet_size.to_le_bytes());
        self.out.extend_from_slice(&thread_id.to_le_bytes());
        self.out.extend_from_slice(payload);
        self.framing += 4;
    }

    fn write_sync(&mut self) {
        self.out.extend_from_slice(&4_u16.to_le_bytes());
        self.out.extend_from_slice(&0x3fff_u16.to_le_bytes());
        self.framing += 4;
    }

    /// Write the important streams first (declarations before any use), then
    /// interleave normal-thread packets by ordering key so a streaming reader
    /// sees them in roughly the source's dispatch order. Sync packets are
    /// spread evenly, keeping the source's count up to one per packet.
    pub(super) fn write_streams(
        mut self,
        important: &BTreeMap<u16, Vec<u8>>,
        normal: &BTreeMap<u16, ThreadOutput>,
        sync_count: u64,
    ) -> Result<(Vec<u8>, u64, u64), TraceError> {
        let important_packets = important
            .iter()
            .map(|(&thread_id, stream)| Ok((thread_id, stream, important_packets(stream)?)))
            .collect::<Result<Vec<_>, TraceError>>()?;
        let thread_packets = normal
            .iter()
            .map(|(&thread_id, output)| (thread_id, output, output.packets()))
            .collect::<Vec<_>>();
        let total = important_packets
            .iter()
            .map(|(_, _, packets)| packets.len())
            .chain(thread_packets.iter().map(|(_, _, packets)| packets.len()))
            .sum::<usize>();
        // Never more syncs than packets (but at least three when the source
        // had them, the threshold readers use to call serial gaps genuine).
        let sync_count = usize::try_from(sync_count)
            .unwrap_or(usize::MAX)
            .min(total.max(3));
        let sync_every = total.div_ceil(sync_count.max(1)).max(1);
        let mut syncs_left = sync_count;
        let mut since_sync = 0_usize;
        let mut tick = |writer: &mut Self| {
            since_sync += 1;
            if syncs_left > 0 && since_sync >= sync_every {
                writer.write_sync();
                syncs_left -= 1;
                since_sync = 0;
            }
        };
        for (thread_id, stream, packets) in &important_packets {
            for range in packets {
                self.write_packet(*thread_id, &stream[range.clone()]);
                tick(&mut self);
            }
        }
        let mut heap = BinaryHeap::new();
        for (index, (thread_id, _, packets)) in thread_packets.iter().enumerate() {
            if let Some((key, _)) = packets.first() {
                heap.push(Reverse((*key, *thread_id, index, 0_usize)));
            }
        }
        while let Some(Reverse((_, thread_id, index, packet))) = heap.pop() {
            let (_, output, packets) = &thread_packets[index];
            let (_, range) = &packets[packet];
            self.write_packet(thread_id, &output.bytes[range.clone()]);
            tick(&mut self);
            if let Some((key, _)) = packets.get(packet + 1) {
                heap.push(Reverse((*key, thread_id, index, packet + 1)));
            }
        }
        for _ in 0..syncs_left {
            self.write_sync();
        }
        Ok((self.out, self.framing, self.savings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renumbering_is_gapless_in_dispatch_order() {
        let mut serials = SerialRenumbering::new();
        let ordinals = (0..200).map(|_| serials.next_ordinal()).collect::<Vec<_>>();
        for ordinal in [3, 64, 65, 130, 199] {
            serials.keep(ordinals[ordinal]);
        }
        serials.freeze();
        assert_eq!(serials.renumber(3), Some(0));
        assert_eq!(serials.renumber(64), Some(1));
        assert_eq!(serials.renumber(65), Some(2));
        assert_eq!(serials.renumber(130), Some(3));
        assert_eq!(serials.renumber(199), Some(4));
        assert_eq!(serials.renumber(4), None);
        assert_eq!(serials.renumber(10_000), None);
    }

    #[test]
    fn aux_fields_are_fragmented_into_bounded_blocks() {
        let payload = vec![7_u8; MAX_AUX_BLOCK + 3];
        let mut out = Vec::new();
        push_aux_field(&mut out, 2, &payload);
        let fields = crate::utrace::parse_protocol5_aux(&out, 0, 0).unwrap();
        assert_eq!(fields.get(&2).map(Vec::len), Some(MAX_AUX_BLOCK + 3));
        assert_eq!(out.len(), payload.len() + 8);
    }

    #[test]
    fn important_streams_are_cut_on_event_boundaries() {
        let mut stream = Vec::new();
        for _ in 0..5 {
            stream.extend_from_slice(&1_u16.to_le_bytes());
            stream.extend_from_slice(&3000_u16.to_le_bytes());
            stream.extend_from_slice(&[0; 3000]);
        }
        let packets = important_packets(&stream).unwrap();
        assert!(packets.len() > 1);
        assert!(packets.iter().all(|range| (range.start % 3004) == 0));
        assert!(important_packets(&stream[..stream.len() - 1]).is_err());
    }
}
