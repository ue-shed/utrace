//! Byte-level builder for synthetic Protocol 7 traces, shared by unit tests
//! so cases do not depend on local captures.
//!
//! Event and spec ids are fixed: CPU scope specs 1 `Outer`, 2 `Child`,
//! 3 `Long`, 4 `Dropped`, 5 `Idle` and 9 `Tagged`, and CPU metadata spec 9
//! `Tagged`. Synced events take consecutive serials in call order.

use std::collections::BTreeMap;

pub(crate) fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(((value & 0x7f) as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) const START: u64 = 1_000_000_000;
pub(crate) const B: u64 = START + 1_000;

pub(crate) const NEW_TRACE: u16 = 16;
pub(crate) const EVENT_SPEC: u16 = 17;
pub(crate) const BATCH: u16 = 18;
pub(crate) const BEGIN_FRAME: u16 = 19;
pub(crate) const END_FRAME: u16 = 20;
pub(crate) const COUNTER: u16 = 21;
pub(crate) const MYSTERY: u16 = 22;
pub(crate) const METADATA_SPEC: u16 = 23;
pub(crate) const METADATA: u16 = 24;
pub(crate) const THREAD_INFO: u16 = 25;

pub(crate) const U8: u8 = 0x00;
pub(crate) const U16: u8 = 0x01;
pub(crate) const U32: u8 = 0x02;
pub(crate) const U64: u8 = 0x03;
pub(crate) const ARRAY: u8 = 0x80;
pub(crate) const ANSI: u8 = 0x88;

pub(crate) const IMPORTANT: u8 = 0x01;
pub(crate) const AUX: u8 = 0x02;
pub(crate) const NO_SYNC: u8 = 0x04;

pub(crate) fn declaration(
    uid: u16,
    flags: u8,
    logger: &str,
    event: &str,
    fields: &[(&str, u16, u16, u8)],
) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(&uid.to_le_bytes());
    data.push(u8::try_from(fields.len()).unwrap());
    data.push(flags);
    data.push(u8::try_from(logger.len()).unwrap());
    data.push(u8::try_from(event.len()).unwrap());
    for (name, offset, size, type_info) in fields {
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&offset.to_le_bytes());
        data.extend_from_slice(&size.to_le_bytes());
        data.push(*type_info);
        data.push(u8::try_from(name.len()).unwrap());
    }
    data.extend_from_slice(logger.as_bytes());
    data.extend_from_slice(event.as_bytes());
    for (name, ..) in fields {
        data.extend_from_slice(name.as_bytes());
    }
    important_event(0, &data)
}

pub(crate) fn important_event(uid: u16, data: &[u8]) -> Vec<u8> {
    let mut bytes = uid.to_le_bytes().to_vec();
    bytes.extend_from_slice(&u16::try_from(data.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(data);
    bytes
}

pub(crate) fn aux_block(field_index: u8, payload: &[u8]) -> Vec<u8> {
    let pack =
        2_u32 | (u32::from(field_index) << 8) | (u32::try_from(payload.len()).unwrap() << 13);
    let mut bytes = pack.to_le_bytes().to_vec();
    bytes.extend_from_slice(payload);
    bytes
}

/// CPU batch records, written as Unreal does: absolute first, then deltas.
#[derive(Default)]
pub(crate) struct Batch {
    bytes: Vec<u8>,
    last: Option<u64>,
}

impl Batch {
    pub(crate) fn cycle(&mut self, cycle: u64, op: u64) {
        let value = match self.last {
            Some(last) => cycle - last,
            None => cycle,
        };
        self.last = Some(cycle);
        push_varint(&mut self.bytes, (value << 2) | op);
    }

    pub(crate) fn enter(mut self, cycle: u64, spec: u32) -> Self {
        self.cycle(cycle, 1);
        push_varint(&mut self.bytes, u64::from(spec) << 1);
        self
    }

    pub(crate) fn enter_metadata(mut self, cycle: u64, metadata_id: u32) -> Self {
        self.cycle(cycle, 1);
        push_varint(&mut self.bytes, (u64::from(metadata_id) << 1) | 1);
        self
    }

    pub(crate) fn leave(mut self, cycle: u64) -> Self {
        self.cycle(cycle, 0);
        self
    }
}

#[derive(Default)]
pub(crate) struct TraceBuilder {
    declarations: Vec<u8>,
    important: Vec<u8>,
    threads: BTreeMap<u16, Vec<u8>>,
    serial: u32,
    thread_info_declared: bool,
}

impl TraceBuilder {
    pub(crate) fn new() -> Self {
        let mut builder = Self::default();
        for declaration in [
            declaration(
                NEW_TRACE,
                NO_SYNC,
                "$Trace",
                "NewTrace",
                &[
                    ("StartCycle", 0, 8, U64),
                    ("CycleFrequency", 8, 8, U64),
                    ("Endian", 16, 2, U16),
                    ("PointerSize", 18, 1, U8),
                ],
            ),
            declaration(
                EVENT_SPEC,
                IMPORTANT | AUX | NO_SYNC,
                "CpuProfiler",
                "EventSpec",
                &[("Id", 0, 4, U32), ("Name", 4, 0, ANSI)],
            ),
            declaration(
                BATCH,
                AUX | NO_SYNC,
                "CpuProfiler",
                "EventBatchV3",
                &[("Data", 0, 0, ARRAY)],
            ),
            declaration(
                BEGIN_FRAME,
                0,
                "Misc",
                "BeginFrame",
                &[("Cycle", 0, 8, U64), ("FrameType", 8, 1, U8)],
            ),
            declaration(
                END_FRAME,
                0,
                "Misc",
                "EndFrame",
                &[("Cycle", 0, 8, U64), ("FrameType", 8, 1, U8)],
            ),
            declaration(
                COUNTER,
                0,
                "Counters",
                "SetValueInt",
                &[
                    ("Cycle", 0, 8, U64),
                    ("Value", 8, 8, U64),
                    ("CounterId", 16, 2, U16),
                ],
            ),
            declaration(MYSTERY, 0, "Game", "Mystery", &[("Value", 0, 4, U32)]),
            declaration(
                METADATA_SPEC,
                IMPORTANT | AUX | NO_SYNC,
                "CpuProfiler",
                "MetadataSpec",
                &[("Id", 0, 4, U32), ("Name", 4, 0, ANSI)],
            ),
            declaration(
                METADATA,
                AUX | NO_SYNC,
                "CpuProfiler",
                "Metadata",
                &[
                    ("Id", 0, 4, U32),
                    ("SpecId", 4, 4, U32),
                    ("Metadata", 8, 0, ARRAY),
                ],
            ),
        ] {
            builder.declarations.extend_from_slice(&declaration);
        }
        let mut new_trace = START.to_le_bytes().to_vec();
        new_trace.extend_from_slice(&10_000_000_u64.to_le_bytes());
        new_trace.extend_from_slice(&0x524d_u16.to_le_bytes());
        new_trace.push(8);
        builder
            .important
            .extend(important_event(NEW_TRACE, &new_trace));
        let specs = [
            (1_u32, "Outer"),
            (2, "Child"),
            (3, "Long"),
            (4, "Dropped"),
            (5, "Idle"),
            (9, "Tagged"),
        ];
        for (id, name) in specs {
            let mut spec = id.to_le_bytes().to_vec();
            spec.extend(aux_block(1, name.as_bytes()));
            builder.important.extend(important_event(EVENT_SPEC, &spec));
        }
        let mut spec = 9_u32.to_le_bytes().to_vec();
        spec.extend(aux_block(1, b"Tagged"));
        builder
            .important
            .extend(important_event(METADATA_SPEC, &spec));
        builder
    }

    pub(crate) fn normal(
        &mut self,
        thread: u16,
        uid: u16,
        synced: bool,
        fixed: &[u8],
        aux: Option<(u8, &[u8])>,
    ) {
        let stream = self.threads.entry(thread).or_default();
        stream.push(u8::try_from(uid << 1).unwrap());
        if synced {
            stream.extend_from_slice(&self.serial.to_le_bytes()[..3]);
            self.serial += 1;
        }
        stream.extend_from_slice(fixed);
        if let Some((index, payload)) = aux {
            stream.extend(aux_block(index, payload));
            stream.push(6);
        }
    }

    pub(crate) fn batch(&mut self, thread: u16, batch: Batch) -> &mut Self {
        self.normal(thread, BATCH, false, &[], Some((0, &batch.bytes)));
        self
    }

    pub(crate) fn frame(&mut self, thread: u16, begin: bool, cycle: u64) -> &mut Self {
        let mut fixed = cycle.to_le_bytes().to_vec();
        fixed.push(0);
        self.normal(
            thread,
            if begin { BEGIN_FRAME } else { END_FRAME },
            true,
            &fixed,
            None,
        );
        self
    }

    pub(crate) fn counter(&mut self, thread: u16, cycle: u64, value: u64) -> &mut Self {
        let mut fixed = cycle.to_le_bytes().to_vec();
        fixed.extend_from_slice(&value.to_le_bytes());
        fixed.extend_from_slice(&7_u16.to_le_bytes());
        self.normal(thread, COUNTER, true, &fixed, None);
        self
    }

    pub(crate) fn metadata(&mut self, thread: u16, metadata_id: u32) -> &mut Self {
        self.metadata_for_spec(thread, metadata_id, 9)
    }

    /// A `CpuProfiler.Metadata` record giving `metadata_id` the scope spec
    /// `spec_id`.
    pub(crate) fn metadata_for_spec(
        &mut self,
        thread: u16,
        metadata_id: u32,
        spec_id: u32,
    ) -> &mut Self {
        let mut fixed = metadata_id.to_le_bytes().to_vec();
        fixed.extend_from_slice(&spec_id.to_le_bytes());
        self.normal(thread, METADATA, false, &fixed, Some((2, &[0x40])));
        self
    }

    /// Name a thread with a `$Trace.ThreadInfo` event (declared on first use,
    /// so traces that name no thread are unchanged).
    pub(crate) fn thread_name(&mut self, thread: u16, name: &str) -> &mut Self {
        if !self.thread_info_declared {
            self.thread_info_declared = true;
            self.declarations.extend(declaration(
                THREAD_INFO,
                IMPORTANT | AUX | NO_SYNC,
                "$Trace",
                "ThreadInfo",
                &[
                    ("ThreadId", 0, 4, U32),
                    ("SystemId", 4, 4, U32),
                    ("SortHint", 8, 4, U32),
                    ("Name", 12, 0, ANSI),
                ],
            ));
        }
        let mut data = u32::from(thread).to_le_bytes().to_vec();
        data.extend_from_slice(&u32::from(thread).to_le_bytes());
        data.extend_from_slice(&0_u32.to_le_bytes());
        data.extend(aux_block(3, name.as_bytes()));
        self.important.extend(important_event(THREAD_INFO, &data));
        self
    }

    pub(crate) fn build(&self) -> Vec<u8> {
        let mut bytes = b"2CRT".to_vec();
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        bytes.extend_from_slice(&[4, 7]);
        let mut packet = |thread: u16, payload: &[u8]| {
            for chunk in payload.chunks(700) {
                bytes.extend_from_slice(&u16::try_from(chunk.len() + 4).unwrap().to_le_bytes());
                bytes.extend_from_slice(&thread.to_le_bytes());
                bytes.extend_from_slice(chunk);
            }
        };
        packet(0, &self.declarations);
        packet(1, &self.important);
        for (thread, stream) in &self.threads {
            packet(*thread, stream);
        }
        bytes.extend_from_slice(&4_u16.to_le_bytes());
        bytes.extend_from_slice(&0x3fff_u16.to_le_bytes());
        bytes
    }
}
