//! CPU scope slicing for `CpuProfiler.EventBatchV3`.
//!
//! Pass one replays every thread's batches with the same cycle rules as
//! `decode_cpu_batch` (absolute-or-delta inference, the late-connect base
//! cycle, and the preamble rebase), pairs enters with leaves on a per-thread
//! stack, and marks the records of scopes whose interval overlaps a window.
//! Pass two replays the same records and re-encodes only the marked ones.
//!
//! Re-encoded records are written as deltas from the previous kept record on
//! the thread. Readers infer "relative" when the encoded value is smaller than
//! the thread's last cycle, so a delta decodes to the original cycle and never
//! looks like the absolute jump that triggers the reader's preamble rebase.

use serde::Serialize;

use super::WindowSet;
use super::writer::push_varint;
use crate::utrace::{TraceError, TraceErrorKind, VarintReader};

/// Fallback slack used by the reader when the cycle frequency is unknown.
const DEFAULT_PREAMBLE_SLACK: u64 = 10_000_000;

pub(super) fn preamble_slack(cycle_frequency: Option<u64>) -> u64 {
    cycle_frequency.unwrap_or(DEFAULT_PREAMBLE_SLACK)
}

/// The reader's cycle context for one batch: the base cycle (scope wrapper
/// timestamp or trace start) and the preamble slack.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct BatchClock {
    pub(super) base_cycle: u64,
    pub(super) slack: u64,
}

/// Per-thread cycle reconstruction, identical to `decode_cpu_batch`.
#[derive(Clone, Copy, Debug, Default)]
struct CpuClock {
    last_cycle: u64,
}

#[derive(Clone, Copy, Debug)]
struct ClockStep {
    cycle: u64,
    rebase_shift: Option<u64>,
}

impl CpuClock {
    fn advance(&mut self, encoded_cycle: u64, base_cycle: u64, slack: u64) -> ClockStep {
        let is_relative = encoded_cycle < self.last_cycle;
        let mut cycle = encoded_cycle;
        if is_relative {
            cycle = cycle.saturating_add(self.last_cycle);
        }
        if cycle < base_cycle {
            cycle = cycle.saturating_add(base_cycle);
        }
        let rebase_shift = (base_cycle > 0
            && self.last_cycle > 0
            && !is_relative
            && self.last_cycle.saturating_sub(base_cycle) < slack
            && cycle > self.last_cycle
            && cycle.saturating_sub(self.last_cycle) > slack)
            .then(|| cycle.saturating_sub(self.last_cycle));
        self.last_cycle = cycle;
        ClockStep {
            cycle,
            rebase_shift,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CpuOp {
    Leave,
    Enter { payload: u64 },
    CoroutineSuspend,
    CoroutineResume,
}

/// One batch record: its header varint and decoded operation.
#[derive(Clone, Copy, Debug)]
struct CpuRecord {
    first: u64,
    op: CpuOp,
    /// Payload varints after the header, in wire order.
    payload: [u64; 2],
    payload_len: usize,
}

fn read_record(reader: &mut VarintReader<'_>) -> Result<CpuRecord, TraceError> {
    let first = reader.read_u64()?;
    let mut payload = [0_u64; 2];
    let (op, payload_len) = match first & 0b11 {
        0b00 => (CpuOp::Leave, 0),
        0b01 => {
            payload[0] = reader.read_u64()?;
            (
                CpuOp::Enter {
                    payload: payload[0],
                },
                1,
            )
        }
        0b10 => {
            payload[0] = reader.read_u64()?;
            (CpuOp::CoroutineSuspend, 1)
        }
        _ => {
            payload[0] = reader.read_u64()?;
            payload[1] = reader.read_u64()?;
            (CpuOp::CoroutineResume, 2)
        }
    };
    Ok(CpuRecord {
        first,
        op,
        payload,
        payload_len,
    })
}

fn metadata_id(payload: u64) -> Result<Option<u32>, TraceError> {
    if payload & 1 == 0 {
        return Ok(None);
    }
    u32::try_from(payload >> 1).map(Some).map_err(|_| {
        TraceError::new(
            TraceErrorKind::MalformedData,
            0,
            "CpuProfiler.EventBatchV3.Data",
            "metadata id does not fit in u32",
        )
    })
}

/// Growable bitset over per-thread record ordinals.
#[derive(Clone, Debug, Default)]
pub(super) struct RecordBits {
    words: Vec<u64>,
}

impl RecordBits {
    fn set(&mut self, index: u64) {
        let word = usize::try_from(index / 64).expect("record ordinal fits usize");
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        self.words[word] |= 1 << (index % 64);
    }

    fn get(&self, index: u64) -> bool {
        usize::try_from(index / 64)
            .ok()
            .and_then(|word| self.words.get(word))
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
    }
}

/// CPU slicing counters, reported per slice.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct CpuSliceReport {
    /// Completed scopes whose interval overlaps a window.
    pub scopes_kept: u64,
    /// Completed scopes entirely outside every window.
    pub scopes_dropped: u64,
    /// Scopes still open at end of trace that began before the last window
    /// ended; their enter record is kept and they stay open in the slice.
    pub open_scopes_kept: u64,
    /// Scopes still open at end of trace that began after every window.
    pub open_scopes_dropped: u64,
    /// Leave records with no open scope; the reader ignores them.
    pub unmatched_leaves_dropped: u64,
    pub records_in: u64,
    pub records_kept: u64,
    pub batches_in: u64,
    pub batches_out: u64,
    /// Threads with coroutine records; all of their records are kept.
    pub coroutine_threads_kept_whole: u64,
    /// Preamble rebases the reader applies to the source.
    pub source_rebases: u64,
    /// Kept scopes whose start the reader shifts with a source rebase; the
    /// slice reports their unshifted start.
    pub rebased_scopes_not_preserved: u64,
    /// Kept records the slice reader would decode to a different cycle.
    pub reencode_mismatches: u64,
    pub metadata_records_kept: u64,
    pub metadata_records_dropped: u64,
    /// Kept metadata records moved to the front of the first normal thread
    /// stream, so each definition precedes every use in dispatch order.
    pub metadata_records_moved_to_front: u64,
    /// Referenced metadata ids defined more than once; their records stay in
    /// place because the active definition depends on position.
    pub metadata_ids_redefined: u64,
    /// Kept metadata scopes that begin, in the source's dispatch order,
    /// before their metadata record. CPU metadata is unsynchronized, so this
    /// is common across threads; the reader resolves such scopes from the
    /// complete metadata catalog, and the slice also defines metadata first.
    pub metadata_scopes_unresolved_in_source: u64,
}

#[derive(Clone, Copy, Debug)]
struct OpenScope {
    enter_record: u64,
    start_cycle: u64,
    metadata_id: Option<u32>,
    defined_at_enter: bool,
    rebased: bool,
}

/// A metadata id referenced by a kept scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct MetadataUse {
    pub(super) metadata_id: u32,
    pub(super) defined_at_enter: bool,
}

/// Pass one state for one thread.
#[derive(Debug, Default)]
pub(super) struct CpuThreadScan {
    clock: CpuClock,
    next_record: u64,
    stack: Vec<OpenScope>,
    kept: RecordBits,
    has_coroutines: bool,
}

impl CpuThreadScan {
    pub(super) fn scan_batch(
        &mut self,
        data: &[u8],
        clock: BatchClock,
        windows: &WindowSet,
        is_defined: &dyn Fn(u32) -> bool,
        uses: &mut Vec<MetadataUse>,
        report: &mut CpuSliceReport,
    ) -> Result<(), TraceError> {
        report.batches_in += 1;
        let mut reader = VarintReader::new(data);
        while !reader.is_empty() {
            let record = read_record(&mut reader)?;
            let ordinal = self.next_record;
            self.next_record += 1;
            report.records_in += 1;
            let step = self
                .clock
                .advance(record.first >> 2, clock.base_cycle, clock.slack);
            if let Some(shift) = step.rebase_shift {
                report.source_rebases += 1;
                for scope in &mut self.stack {
                    scope.start_cycle = scope.start_cycle.saturating_add(shift);
                    scope.rebased = true;
                }
            }
            match record.op {
                CpuOp::Enter { payload } => {
                    let metadata_id = metadata_id(payload)?;
                    self.stack.push(OpenScope {
                        enter_record: ordinal,
                        start_cycle: step.cycle,
                        metadata_id,
                        defined_at_enter: metadata_id.is_some_and(is_defined),
                        rebased: false,
                    });
                }
                CpuOp::Leave => {
                    let Some(scope) = self.stack.pop() else {
                        report.unmatched_leaves_dropped += 1;
                        continue;
                    };
                    if windows.overlaps(scope.start_cycle, step.cycle) {
                        self.keep_scope(scope, uses, report);
                        self.kept.set(ordinal);
                        report.scopes_kept += 1;
                    } else {
                        report.scopes_dropped += 1;
                    }
                }
                CpuOp::CoroutineSuspend | CpuOp::CoroutineResume => {
                    // Coroutine suspend/resume moves whole stack segments
                    // between ids; the thread is kept whole instead.
                    self.has_coroutines = true;
                }
            }
        }
        Ok(())
    }

    fn keep_scope(
        &mut self,
        scope: OpenScope,
        uses: &mut Vec<MetadataUse>,
        report: &mut CpuSliceReport,
    ) {
        self.kept.set(scope.enter_record);
        if scope.rebased {
            report.rebased_scopes_not_preserved += 1;
        }
        if let Some(metadata_id) = scope.metadata_id {
            if !scope.defined_at_enter {
                report.metadata_scopes_unresolved_in_source += 1;
            }
            uses.push(MetadataUse {
                metadata_id,
                defined_at_enter: scope.defined_at_enter,
            });
        }
    }

    /// Resolve scopes still open at end of trace: an open scope overlaps every
    /// window that ends after it began.
    pub(super) fn finish(
        &mut self,
        windows: &WindowSet,
        uses: &mut Vec<MetadataUse>,
        report: &mut CpuSliceReport,
    ) -> CpuThreadPlan {
        for scope in std::mem::take(&mut self.stack) {
            if windows.overlaps_open(scope.start_cycle) {
                self.keep_scope(scope, uses, report);
                report.open_scopes_kept += 1;
            } else {
                report.open_scopes_dropped += 1;
            }
        }
        if self.has_coroutines {
            report.coroutine_threads_kept_whole += 1;
        }
        CpuThreadPlan {
            kept: std::mem::take(&mut self.kept),
            keep_all: self.has_coroutines,
        }
    }

    pub(super) fn has_coroutines(&self) -> bool {
        self.has_coroutines
    }
}

/// Which records of a thread pass two keeps.
#[derive(Debug, Default)]
pub(super) struct CpuThreadPlan {
    kept: RecordBits,
    keep_all: bool,
}

/// Pass two state for one thread.
#[derive(Debug, Default)]
pub(super) struct CpuThreadWriter {
    source: CpuClock,
    next_record: u64,
    out_last: u64,
}

impl CpuThreadWriter {
    /// Re-encode the kept records of one source batch into `out`, returning
    /// how many records were written. `output` is the clock the slice reader
    /// will use for this batch; it only feeds the mismatch check.
    pub(super) fn reencode_batch(
        &mut self,
        data: &[u8],
        source: BatchClock,
        output: BatchClock,
        plan: &CpuThreadPlan,
        out: &mut Vec<u8>,
        report: &mut CpuSliceReport,
    ) -> Result<u64, TraceError> {
        let mut reader = VarintReader::new(data);
        let mut written = 0_u64;
        while !reader.is_empty() {
            let record = read_record(&mut reader)?;
            let ordinal = self.next_record;
            self.next_record += 1;
            let cycle = self
                .source
                .advance(record.first >> 2, source.base_cycle, source.slack)
                .cycle;
            if !(plan.keep_all || plan.kept.get(ordinal)) {
                continue;
            }
            let (value, relative) = self.encode_cycle(cycle)?;
            if self.slice_decodes_differently(cycle, value, relative, output) {
                report.reencode_mismatches += 1;
            }
            self.out_last = cycle;
            let header = value
                .checked_mul(4)
                .map(|value| value | (record.first & 0b11))
                .ok_or_else(|| {
                    TraceError::new(
                        TraceErrorKind::MalformedData,
                        0,
                        "CpuProfiler.EventBatchV3.Data",
                        "cycle is too large to re-encode",
                    )
                })?;
            push_varint(out, header);
            for payload in &record.payload[..record.payload_len] {
                push_varint(out, *payload);
            }
            written += 1;
        }
        report.records_kept += written;
        Ok(written)
    }

    fn encode_cycle(&self, cycle: u64) -> Result<(u64, bool), TraceError> {
        if cycle < self.out_last {
            return Err(TraceError::new(
                TraceErrorKind::MalformedData,
                0,
                "CpuProfiler.EventBatchV3.Data",
                "decoded CPU cycles went backwards",
            ));
        }
        let delta = cycle - self.out_last;
        Ok(if self.out_last > 0 && delta < self.out_last {
            (delta, true)
        } else {
            (cycle, false)
        })
    }

    /// Replay the slice reader's rules for one emitted record.
    fn slice_decodes_differently(
        &self,
        cycle: u64,
        value: u64,
        relative: bool,
        output: BatchClock,
    ) -> bool {
        let mut clock = CpuClock {
            last_cycle: self.out_last,
        };
        debug_assert_eq!(value < self.out_last, relative);
        let step = clock.advance(value, output.base_cycle, output.slack);
        step.cycle != cycle || step.rebase_shift.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utrace_slice::SliceWindow;

    fn enter(out: &mut Vec<u8>, cycle: u64, spec: u64) {
        push_varint(out, (cycle << 2) | 1);
        push_varint(out, spec << 1);
    }

    fn leave(out: &mut Vec<u8>, cycle: u64) {
        push_varint(out, cycle << 2);
    }

    fn windows(ranges: &[(u64, u64)]) -> WindowSet {
        WindowSet::new(
            &ranges
                .iter()
                .map(|&(start_cycle, end_cycle)| SliceWindow {
                    start_cycle,
                    end_cycle,
                })
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }

    /// Decode re-encoded records with the reader's clock and return cycles.
    fn decode_cycles(data: &[u8], base: u64) -> Vec<(u64, u64)> {
        let mut clock = CpuClock::default();
        let mut reader = VarintReader::new(data);
        let mut cycles = Vec::new();
        while !reader.is_empty() {
            let record = read_record(&mut reader).unwrap();
            let step = clock.advance(record.first >> 2, base, DEFAULT_PREAMBLE_SLACK);
            assert!(step.rebase_shift.is_none());
            cycles.push((record.first & 3, step.cycle));
        }
        cycles
    }

    #[test]
    fn kept_records_round_trip_through_the_reader_clock() {
        let base = 1_000_000_000;
        // Batch one: absolute then deltas, as Unreal writes it.
        let mut first = Vec::new();
        enter(&mut first, base + 100, 1); // outer, spans the window
        enter(&mut first, 10, 2); // dropped child, before the window
        leave(&mut first, 10);
        let mut second = Vec::new();
        enter(&mut second, base + 5_000, 3); // inside the window
        leave(&mut second, 50);
        leave(&mut second, 1_000); // closes outer
        let windows = windows(&[(base + 4_000, base + 6_000)]);

        let mut scan = CpuThreadScan::default();
        let mut uses = Vec::new();
        let mut report = CpuSliceReport::default();
        for batch in [&first, &second] {
            scan.scan_batch(
                batch,
                BatchClock {
                    base_cycle: base,
                    slack: 10_000_000,
                },
                &windows,
                &|_| true,
                &mut uses,
                &mut report,
            )
            .unwrap();
        }
        let plan = scan.finish(&windows, &mut uses, &mut report);
        assert_eq!((report.scopes_kept, report.scopes_dropped), (2, 1));

        let mut writer = CpuThreadWriter::default();
        let mut out = Vec::new();
        let clock = BatchClock {
            base_cycle: base,
            slack: 10_000_000,
        };
        for batch in [&first, &second] {
            writer
                .reencode_batch(batch, clock, clock, &plan, &mut out, &mut report)
                .unwrap();
        }
        assert_eq!(report.reencode_mismatches, 0);
        assert_eq!(
            decode_cycles(&out, base),
            vec![
                (1, base + 100),
                (1, base + 5_000),
                (0, base + 5_050),
                (0, base + 6_050)
            ]
        );
    }

    #[test]
    fn coroutine_records_keep_the_thread_whole() {
        let mut batch = Vec::new();
        enter(&mut batch, 1_000_000_000, 1);
        push_varint(&mut batch, (5 << 2) | 0b10);
        push_varint(&mut batch, 0);
        let windows = windows(&[(0, 1)]);
        let mut scan = CpuThreadScan::default();
        let mut report = CpuSliceReport::default();
        scan.scan_batch(
            &batch,
            BatchClock {
                base_cycle: 0,
                slack: 1,
            },
            &windows,
            &|_| true,
            &mut Vec::new(),
            &mut report,
        )
        .unwrap();
        let plan = scan.finish(&windows, &mut Vec::new(), &mut report);
        assert!(plan.keep_all);
        assert_eq!(report.coroutine_threads_kept_whole, 1);
    }
}
