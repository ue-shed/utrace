//! Elision summaries of lossy indexes built with a minimum scope duration.
//!
//! Each stored CPU page has a summary of the scopes the build dropped near
//! it (see `persist::elision_summaries`): per spec, the dropped scopes'
//! count, inclusive and self time, and per spec of the nearest kept
//! enclosing scope, the time its dropped direct children left in its self
//! time. Summaries are stored in blocks of consecutive page ordinals in
//! their own region, so only range timer statistics and ranged scope totals
//! read them; interval and overview queries never do.
//!
//! A block's raw bytes are its pages' summaries in page order. Each summary
//! is column-wise: dropped row count and hidden row count, then the dropped
//! rows' spec deltas, counts minus one, inclusive cycles and children cycles
//! (inclusive minus self), then the hidden rows' spec deltas and cycles, all
//! varints. Spec ids are strictly increasing within a list; the first delta
//! is from 0.

use std::sync::Arc;

use rustc_hash::FxHashMap;

use super::IndexError;
use super::format::{BLOB_REF_LEN, BlobRef, Cursor, PutLe, SectionKind};
use super::model::CycleRange;
use super::reader::{TraceIndex, fixed_count};
use super::source::RangeSource;
use crate::utrace_monotonic_timeline::persist::{DroppedTotals, ElisionSummary};
use crate::utrace_timer_stats::{DroppedEstimate, TimerCorrections};

/// Raw bytes after which the builder closes a summary block.
pub(crate) const ELISION_BLOCK_BYTES: usize = 64 * 1024;
/// Upper bound on pages in one summary block.
pub(crate) const MAX_ELISION_BLOCK_PAGES: u32 = 1 << 16;
/// First page ordinal u32, page count u32, blob reference.
pub(crate) const ELISION_DIRECTORY_ENTRY_LEN: usize = 8 + BLOB_REF_LEN;

/// One block of consecutive pages' summaries.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct ElisionBlock {
    pub(crate) first_page: u32,
    pub(crate) page_count: u32,
    pub(crate) blob: BlobRef,
}

impl ElisionBlock {
    fn end_page(&self) -> u64 {
        u64::from(self.first_page) + u64::from(self.page_count)
    }
}

pub(crate) fn encode_summary(summary: &ElisionSummary, out: &mut Vec<u8>) {
    out.put_varint(summary.dropped.len() as u64);
    out.put_varint(summary.hidden.len() as u64);
    put_spec_deltas(out, summary.dropped.iter().map(|(spec, _)| *spec));
    for (_, totals) in &summary.dropped {
        out.put_varint(totals.count - 1);
    }
    for (_, totals) in &summary.dropped {
        out.put_varint(totals.inclusive_cycles);
    }
    for (_, totals) in &summary.dropped {
        out.put_varint(totals.inclusive_cycles - totals.self_cycles);
    }
    put_spec_deltas(out, summary.hidden.iter().map(|(spec, _)| *spec));
    for (_, cycles) in &summary.hidden {
        out.put_varint(*cycles);
    }
}

fn put_spec_deltas(out: &mut Vec<u8>, specs: impl Iterator<Item = u32>) {
    let mut previous = 0;
    for spec in specs {
        out.put_varint(u64::from(spec - previous));
        previous = spec;
    }
}

fn read_specs(
    cursor: &mut Cursor<'_>,
    count: usize,
    path: &'static str,
) -> Result<Vec<u32>, IndexError> {
    let mut specs = Vec::with_capacity(count);
    let mut previous = 0_u32;
    for index in 0..count {
        let delta = cursor.varint_u32(path)?;
        if index > 0 && delta == 0 {
            return Err(IndexError::malformed(
                path,
                "spec ids are not strictly sorted",
            ));
        }
        previous = previous
            .checked_add(delta)
            .ok_or_else(|| IndexError::malformed(path, "spec id overflows"))?;
        specs.push(previous);
    }
    Ok(specs)
}

/// One page's summary. Row counts are checked against the bytes left
/// (every dropped row takes at least four bytes, every hidden row two)
/// before anything is allocated.
pub(crate) fn decode_summary(cursor: &mut Cursor<'_>) -> Result<ElisionSummary, IndexError> {
    let dropped_count = cursor.varint("Elision.DroppedCount")?;
    let hidden_count = cursor.varint("Elision.HiddenCount")?;
    let dropped_capacity =
        cursor.capacity::<(u32, DroppedTotals)>(dropped_count, 4, "Elision.Dropped")?;
    let hidden_capacity = cursor.capacity::<(u32, u64)>(hidden_count, 2, "Elision.Hidden")?;
    let specs = read_specs(cursor, dropped_capacity, "Elision.DroppedSpec")?;
    let mut dropped = specs
        .into_iter()
        .map(|spec| (spec, DroppedTotals::default()))
        .collect::<Vec<_>>();
    for (_, totals) in &mut dropped {
        totals.count = cursor
            .varint("Elision.Count")?
            .checked_add(1)
            .ok_or_else(|| IndexError::malformed("Elision.Count", "count overflows"))?;
    }
    for (_, totals) in &mut dropped {
        totals.inclusive_cycles = cursor.varint("Elision.Inclusive")?;
    }
    for (_, totals) in &mut dropped {
        let children = cursor.varint("Elision.Children")?;
        totals.self_cycles = totals
            .inclusive_cycles
            .checked_sub(children)
            .ok_or_else(|| {
                IndexError::malformed("Elision.Children", "children exceed inclusive time")
            })?;
    }
    let specs = read_specs(cursor, hidden_capacity, "Elision.HiddenSpec")?;
    let mut hidden = Vec::with_capacity(hidden_capacity);
    for spec in specs {
        hidden.push((spec, cursor.varint("Elision.Hidden")?));
    }
    Ok(ElisionSummary { dropped, hidden })
}

/// Group page summaries into blocks of about [`ELISION_BLOCK_BYTES`] raw
/// bytes. Returns each block's first page, page count and raw bytes.
pub(crate) fn encode_blocks(summaries: &[ElisionSummary]) -> Vec<(u32, u32, Vec<u8>)> {
    let mut blocks = Vec::new();
    let mut block = Vec::new();
    let mut first = 0_u32;
    let mut count = 0_u32;
    for (ordinal, summary) in summaries.iter().enumerate() {
        if count == 0 {
            first = ordinal as u32;
        }
        encode_summary(summary, &mut block);
        count += 1;
        if block.len() >= ELISION_BLOCK_BYTES || count == MAX_ELISION_BLOCK_PAGES {
            blocks.push((first, count, std::mem::take(&mut block)));
            count = 0;
        }
    }
    if count > 0 {
        blocks.push((first, count, block));
    }
    blocks
}

fn decode_block(
    block: ElisionBlock,
    bytes: Vec<u8>,
) -> Result<(Vec<ElisionSummary>, usize), IndexError> {
    let mut cursor = Cursor::new(&bytes);
    // Every summary takes at least its two row counts.
    let capacity =
        cursor.capacity::<ElisionSummary>(u64::from(block.page_count), 2, "ElisionBlock")?;
    let mut summaries = Vec::with_capacity(capacity);
    let mut heap_bytes = capacity * size_of::<ElisionSummary>();
    for _ in 0..block.page_count {
        let summary = decode_summary(&mut cursor)?;
        heap_bytes += summary.dropped.capacity() * size_of::<(u32, DroppedTotals)>()
            + summary.hidden.capacity() * size_of::<(u32, u64)>();
        summaries.push(summary);
    }
    cursor.finish("ElisionBlock")?;
    Ok((summaries, heap_bytes))
}

/// Decode the summary directory: blocks cover page ordinals `0..page_count`
/// contiguously, in order.
pub(crate) fn decode_directory(
    bytes: &[u8],
    page_count: u64,
    file_len: u64,
    blob_codec: super::format::Codec,
) -> Result<Vec<ElisionBlock>, IndexError> {
    let count = fixed_count(bytes, ELISION_DIRECTORY_ENTRY_LEN, "ElisionDirectory")?;
    let mut cursor = Cursor::new(bytes);
    let mut blocks = Vec::with_capacity(count);
    let mut next = 0_u64;
    for _ in 0..count {
        let block = ElisionBlock {
            first_page: cursor.u32("ElisionBlock.FirstPage")?,
            page_count: cursor.u32("ElisionBlock.PageCount")?,
            blob: BlobRef::decode(&mut cursor.reader, file_len, blob_codec)?,
        };
        if u64::from(block.first_page) != next
            || block.page_count == 0
            || block.page_count > MAX_ELISION_BLOCK_PAGES
        {
            return Err(IndexError::malformed(
                "ElisionDirectory",
                "blocks do not cover consecutive pages",
            ));
        }
        next = block.end_page();
        blocks.push(block);
    }
    if next != page_count {
        return Err(IndexError::malformed(
            "ElisionDirectory",
            "blocks do not cover every page",
        ));
    }
    Ok(blocks)
}

/// One page's summary inside its decoded, shared block.
pub(crate) struct PageElision {
    block: Arc<Vec<ElisionSummary>>,
    offset: usize,
}

impl PageElision {
    pub(crate) fn summary(&self) -> &ElisionSummary {
        &self.block[self.offset]
    }
}

/// Summary corrections for a range, and whether any page was only partly
/// inside it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RangeElision {
    pub(crate) corrections: TimerCorrections,
    pub(crate) prorated: bool,
}

/// Share of a page's summary that a half-open range gets: 1 when the page's
/// cycle span `[begin, end]` lies inside the range, else the part of the
/// span inside it (a single-cycle page counts when its cycle is inside).
pub(crate) fn page_fraction(begin: u64, end: u64, range: CycleRange) -> f64 {
    if begin >= range.end_cycle || end < range.start_cycle {
        return 0.0;
    }
    if range.start_cycle <= begin && end <= range.end_cycle {
        return 1.0;
    }
    let inside = end
        .min(range.end_cycle)
        .saturating_sub(begin.max(range.start_cycle));
    inside as f64 / end.saturating_sub(begin).max(1) as f64
}

impl<S: RangeSource> TraceIndex<S> {
    /// Whether this index stores elision summaries.
    pub(crate) fn has_elision_summaries(&self) -> bool {
        self.manifest()
            .section(SectionKind::ElisionDirectory)
            .is_some()
    }

    /// Summaries of the given page ordinals (sorted or not), in their
    /// order, with one block fetch round for all misses.
    pub(crate) fn elision_summaries(
        &self,
        ordinals: &[usize],
    ) -> Result<Vec<PageElision>, IndexError> {
        let blocks = self.elision_directory()?;
        let mut located = Vec::with_capacity(ordinals.len());
        let mut wanted = Vec::new();
        for &ordinal in ordinals {
            let index = blocks.partition_point(|block| block.end_page() <= ordinal as u64);
            let block = blocks.get(index).ok_or_else(|| {
                IndexError::malformed("ElisionDirectory", "page ordinal out of range")
            })?;
            if wanted.last() != Some(block) {
                wanted.push(*block);
            }
            located.push((ordinal, *block));
        }
        wanted.dedup();
        let decoded = self.load_cached(
            &self.elision_blocks,
            &wanted,
            |block| Ok(block.blob),
            decode_block,
            "elision summary block",
            |profile| &mut profile.section_decode_ms,
        )?;
        let by_block = wanted.into_iter().zip(decoded).collect::<FxHashMap<_, _>>();
        Ok(located
            .into_iter()
            .map(|(ordinal, block)| PageElision {
                block: Arc::clone(&by_block[&block]),
                offset: ordinal - block.first_page as usize,
            })
            .collect())
    }

    /// Prorated summaries of the pages of the selected threads that the
    /// range touches, restricted to `specs` when given. `None` when the
    /// index has no summaries.
    pub(crate) fn range_elision(
        &self,
        thread_filter: Option<u16>,
        range: CycleRange,
        specs: Option<&[u32]>,
    ) -> Result<Option<RangeElision>, IndexError> {
        if !self.has_elision_summaries() {
            return Ok(None);
        }
        let directory = self.directory()?;
        let mut ordinals = Vec::new();
        let mut fractions = Vec::new();
        for thread in self.threads() {
            if thread_filter.is_some_and(|wanted| wanted != thread.thread_id) {
                continue;
            }
            for ordinal in self.thread_pages(thread) {
                let entry = directory.get(ordinal).ok_or_else(|| {
                    IndexError::malformed("Thread", "pages are outside the directory")
                })?;
                let fraction = page_fraction(entry.begin_cycle, entry.end_cycle, range);
                if fraction <= 0.0 {
                    continue;
                }
                ordinals.push(ordinal);
                fractions.push(fraction);
            }
        }
        let mut corrections = TimerCorrections::default();
        let mut prorated = false;
        for (page, fraction) in self
            .elision_summaries(&ordinals)?
            .into_iter()
            .zip(fractions)
        {
            let summary = page.summary();
            if summary.is_empty() {
                continue;
            }
            let selected = |spec: &u32| specs.is_none_or(|specs| specs.binary_search(spec).is_ok());
            let mut used = false;
            for (spec, totals) in summary.dropped.iter().filter(|(spec, _)| selected(spec)) {
                let estimate = corrections
                    .dropped
                    .entry(*spec)
                    .or_insert(DroppedEstimate::default());
                estimate.count += totals.count as f64 * fraction;
                estimate.inclusive_cycles += totals.inclusive_cycles as f64 * fraction;
                estimate.self_cycles += totals.self_cycles as f64 * fraction;
                used = true;
            }
            for (spec, cycles) in summary.hidden.iter().filter(|(spec, _)| selected(spec)) {
                *corrections.hidden.entry(*spec).or_default() += *cycles as f64 * fraction;
                used = true;
            }
            prorated |= used && fraction < 1.0;
        }
        Ok(Some(RangeElision {
            corrections,
            prorated,
        }))
    }

    /// The summary directory, read with the core sections (see
    /// `load_core`) or on its own.
    fn elision_directory(&self) -> Result<&[ElisionBlock], IndexError> {
        self.load_core()?;
        if let Some(blocks) = self.elision_directory.get() {
            return Ok(blocks);
        }
        let bytes = self
            .read_section(SectionKind::ElisionDirectory)?
            .unwrap_or_default();
        self.set_elision_directory(&bytes)?;
        Ok(self.elision_directory.get().expect("directory loaded"))
    }

    pub(crate) fn set_elision_directory(&self, bytes: &[u8]) -> Result<(), IndexError> {
        if self.elision_directory.get().is_none() {
            let blocks = decode_directory(
                bytes,
                self.manifest().page_count,
                self.file_len(),
                self.manifest().blob_codec,
            )?;
            let _ = self.elision_directory.set(blocks);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utrace_index::format::Codec;

    fn sample(seed: u32) -> ElisionSummary {
        ElisionSummary {
            dropped: vec![
                (
                    seed,
                    DroppedTotals {
                        count: 1,
                        inclusive_cycles: 0,
                        self_cycles: 0,
                    },
                ),
                (
                    seed + 7,
                    DroppedTotals {
                        count: 900,
                        inclusive_cycles: u64::MAX,
                        self_cycles: 3,
                    },
                ),
            ],
            hidden: vec![(0, 5), (u32::MAX, u64::MAX)],
        }
    }

    fn decode_all(bytes: &[u8], pages: u32) -> Result<Vec<ElisionSummary>, IndexError> {
        let block = ElisionBlock {
            first_page: 0,
            page_count: pages,
            blob: BlobRef {
                offset: 0,
                stored_len: bytes.len() as u32,
                raw_len: bytes.len() as u32,
                checksum: 0,
            },
        };
        decode_block(block, bytes.to_vec()).map(|(summaries, _)| summaries)
    }

    #[test]
    fn summaries_round_trip_in_blocks() {
        let mut summaries = (0..5_000).map(sample).collect::<Vec<_>>();
        summaries[3] = ElisionSummary::default();
        let blocks = encode_blocks(&summaries);
        assert!(blocks.len() > 1);
        let mut next = 0;
        let mut decoded = Vec::new();
        for (first, count, bytes) in &blocks {
            assert_eq!(*first, next);
            next += count;
            decoded.extend(decode_all(bytes, *count).unwrap());
        }
        assert_eq!(decoded, summaries);
    }

    #[test]
    fn damaged_summaries_and_directories_are_rejected() {
        let mut bytes = Vec::new();
        encode_summary(&sample(1), &mut bytes);
        // Every truncation fails; so do trailing bytes and a missing page.
        for len in 0..bytes.len() {
            assert!(decode_all(&bytes[..len], 1).is_err(), "{len}");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode_all(&longer, 1).is_err());
        assert!(decode_all(&bytes, 2).is_err());
        // Row counts beyond the remaining bytes fail before allocating.
        for (dropped, hidden) in [(u64::MAX, 0), (0, u64::MAX), (1 << 40, 1 << 40)] {
            let mut huge = Vec::new();
            huge.put_varint(dropped);
            huge.put_varint(hidden);
            huge.extend_from_slice(&[0; 16]);
            assert!(decode_all(&huge, 1).is_err());
        }
        // Children longer than the inclusive time, or unsorted specs.
        let mut bad = Vec::new();
        for value in [1, 0, 5, 0, 3, 4] {
            bad.put_varint(value);
        }
        assert!(decode_all(&bad, 1).is_err());
        let mut unsorted = Vec::new();
        for value in [0, 2, 3, 0, 1, 1] {
            unsorted.put_varint(value);
        }
        assert!(decode_all(&unsorted, 1).is_err());
        assert!(decode_all(&[0, 0], u32::MAX).is_err());

        let blob = |offset: u64| BlobRef {
            offset,
            stored_len: 8,
            raw_len: 8,
            checksum: 0,
        };
        let directory = |entries: &[(u32, u32)]| {
            let mut bytes = Vec::new();
            for (index, (first, count)) in entries.iter().enumerate() {
                bytes.put_u32(*first);
                bytes.put_u32(*count);
                blob(16 + 8 * index as u64).encode(&mut bytes);
            }
            bytes
        };
        let decode = |bytes: &[u8], pages| decode_directory(bytes, pages, 1_000, Codec::Raw);
        assert_eq!(decode(&directory(&[(0, 2), (2, 3)]), 5).unwrap().len(), 2);
        for (entries, pages) in [
            (&[(0, 2), (3, 3)][..], 6),
            (&[(0, 2), (2, 3)][..], 6),
            (&[(1, 2)][..], 3),
            (&[(0, 0)][..], 0),
            (
                &[(0, MAX_ELISION_BLOCK_PAGES + 1)][..],
                u64::from(MAX_ELISION_BLOCK_PAGES) + 1,
            ),
        ] {
            assert!(decode(&directory(entries), pages).is_err(), "{entries:?}");
        }
        let mut short = directory(&[(0, 2)]);
        short.pop();
        assert!(decode(&short, 2).is_err());
    }

    #[test]
    fn page_fractions_prorate_only_partial_pages() {
        let range = CycleRange::new(100, 200);
        assert_eq!(page_fraction(100, 200, range), 1.0);
        assert_eq!(page_fraction(120, 150, range), 1.0);
        assert_eq!(page_fraction(50, 150, range), 0.5);
        assert_eq!(page_fraction(150, 250, range), 0.5);
        assert_eq!(page_fraction(0, 99, range), 0.0);
        assert_eq!(page_fraction(200, 300, range), 0.0);
        assert_eq!(page_fraction(150, 150, range), 1.0);
        assert_eq!(page_fraction(200, 200, range), 0.0);
        assert_eq!(page_fraction(0, 400, range), 0.25);
    }
}
