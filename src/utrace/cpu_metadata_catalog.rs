//! Complete CPU metadata catalog, gathered before normal-event dispatch.
//!
//! `CpuProfiler.Metadata` and `CpuProfiler.EventBatchV3` are both `no_sync`
//! events. The serial merge orders an unsynchronized event only within its own
//! thread, right after that thread's preceding synced event, so a batch on one
//! thread and a metadata record on another have no defined relative order. In
//! real captures scopes routinely reference ids defined on other threads, and
//! the merge often places the definition later. Resolving ids as batches were
//! dispatched therefore dropped those scopes, by an amount that depended on
//! unrelated synced traffic.
//!
//! The catalog is read from every thread stream before dispatch, so every CPU
//! path resolves against it. An id defined once resolves to that definition
//! wherever it is used. An id defined more than once resolves, in dispatch
//! order, to its latest dispatched definition; a use dispatched before any of
//! its definitions resolves to the first definition in thread-id and stream
//! order. Only redefined ids are tracked during dispatch, so the extra state
//! stays proportional to them.

use rustc_hash::FxHashSet;

use super::*;
use crate::utrace_dispatch::SerialDispatchPreparation;

/// Every metadata id in the capture with its first definition.
#[derive(Debug, Default)]
pub(super) struct CpuMetadataCatalog {
    records: FxHashMap<u32, CpuMetadataRecord>,
    redefined: FxHashSet<u32>,
}

impl CpuMetadataCatalog {
    fn is_redefined(&self, metadata_id: u32) -> bool {
        self.redefined.contains(&metadata_id)
    }

    #[cfg(feature = "utrace-parallel")]
    pub(super) fn has_redefinitions(&self) -> bool {
        !self.redefined.is_empty()
    }

    /// Catalog of the given definitions, in order.
    #[cfg(all(test, feature = "utrace-parallel"))]
    pub(super) fn from_definitions(records: impl IntoIterator<Item = CpuMetadataRecord>) -> Self {
        let mut catalog = Self::default();
        for record in records {
            catalog.define(record);
        }
        catalog
    }

    fn define(&mut self, record: CpuMetadataRecord) {
        match self.records.entry(record.metadata_id) {
            std::collections::hash_map::Entry::Occupied(_) => {
                self.redefined.insert(record.metadata_id);
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(record);
            }
        }
    }

    /// Final records after dispatch: each redefined id takes its last
    /// dispatched definition, as the dashboard catalog always reported.
    pub(super) fn into_records(
        self,
        dispatched: FxHashMap<u32, CpuMetadataRecord>,
    ) -> FxHashMap<u32, CpuMetadataRecord> {
        let mut records = self.records;
        records.extend(dispatched);
        records
    }
}

impl CpuMetadataLookup for CpuMetadataCatalog {
    fn get_at(&self, metadata_id: u32, _generation: u64) -> Option<&CpuMetadataRecord> {
        self.records.get(&metadata_id)
    }
}

/// Dispatch-order view of the catalog: redefined ids follow their dispatched
/// definitions, every other id resolves straight from the catalog.
pub(super) struct DispatchedCpuMetadata<'a> {
    catalog: &'a CpuMetadataCatalog,
    current: FxHashMap<u32, CpuMetadataRecord>,
}

impl<'a> DispatchedCpuMetadata<'a> {
    pub(super) fn new(catalog: &'a CpuMetadataCatalog) -> Self {
        Self {
            catalog,
            current: FxHashMap::default(),
        }
    }

    /// Apply a dispatched `CpuProfiler.Metadata` event and return the record
    /// now in effect for its id. Only redefined ids are decoded again; every
    /// other id is already final in the catalog.
    pub(super) fn dispatch(
        &mut self,
        event: &EventTypeInfo,
        data: &[u8],
        specs: &BTreeMap<u32, CpuMetadataSpec>,
        cache: Option<&mut CpuMetadataCache>,
    ) -> Result<Option<&CpuMetadataRecord>, TraceError> {
        let metadata_id = read_u32_field(event, data, "Id", 0)?;
        if self.catalog.is_redefined(metadata_id) {
            let record = decode_cpu_metadata_record(event, data, specs, cache, 0)?;
            self.current.insert(metadata_id, record);
        }
        Ok(self.get_at(metadata_id, 0))
    }

    pub(super) fn into_dispatched(self) -> FxHashMap<u32, CpuMetadataRecord> {
        self.current
    }
}

impl CpuMetadataLookup for DispatchedCpuMetadata<'_> {
    fn get_at(&self, metadata_id: u32, _generation: u64) -> Option<&CpuMetadataRecord> {
        self.current
            .get(&metadata_id)
            .or_else(|| self.catalog.records.get(&metadata_id))
    }
}

/// Read every `CpuProfiler.Metadata` record in the capture.
///
/// When `serials` is supplied the same framing pass also prepares the serial
/// dispatch origin, which dispatch would otherwise compute with its own pass,
/// so the catalog costs no extra pass over the streams.
pub(super) fn collect_cpu_metadata_catalog(
    streams: &crate::utrace_streams::StreamMap,
    registry: &BTreeMap<u16, &EventTypeInfo>,
    metadata_event: &EventTypeInfo,
    specs: &BTreeMap<u32, CpuMetadataSpec>,
    cache: &mut CpuMetadataCache,
    serials: Option<&mut SerialDispatchPreparation>,
) -> Result<CpuMetadataCatalog, TraceError> {
    let mut catalog = CpuMetadataCatalog::default();
    for data in metadata_event_payloads(streams, registry, metadata_event.uid, serials)? {
        catalog.define(decode_cpu_metadata_record(
            metadata_event,
            data,
            specs,
            Some(cache),
            0,
        )?);
    }
    Ok(catalog)
}

/// Borrowed payloads of every metadata event, in thread-id then stream order,
/// noting synced serials into `serials` when supplied. Threads are framed
/// independently, in parallel when the feature allows; decoding stays serial
/// so the bounded detail cache and definition order are deterministic.
fn metadata_event_payloads<'a>(
    streams: &'a crate::utrace_streams::StreamMap,
    registry: &BTreeMap<u16, &EventTypeInfo>,
    metadata_uid: u16,
    serials: Option<&mut SerialDispatchPreparation>,
) -> Result<Vec<&'a [u8]>, TraceError> {
    #[cfg(feature = "utrace-parallel")]
    let per_thread = {
        use rayon::prelude::*;
        let serials = serials.as_deref();
        streams
            .range(2..)
            .collect::<Vec<_>>()
            .into_par_iter()
            .map(|(&thread_id, stream)| {
                let mut payloads = Vec::new();
                let mut synced_events = 0_usize;
                crate::utrace_dispatch::visit_normal_thread_events(
                    thread_id,
                    stream,
                    registry,
                    |event| {
                        if let (Some(serials), Some(serial)) = (serials, event.serial) {
                            serials.note_shared(serial.raw());
                            synced_events = synced_events.saturating_add(1);
                        }
                        if event.uid == metadata_uid {
                            payloads.push(event.data);
                        }
                        Ok(())
                    },
                )?;
                if let Some(serials) = serials {
                    serials.count_shared(synced_events);
                }
                Ok::<_, TraceError>(payloads)
            })
            .collect::<Vec<_>>()
    };
    #[cfg(not(feature = "utrace-parallel"))]
    let per_thread = {
        let mut serials = serials;
        streams
            .range(2..)
            .map(|(&thread_id, stream)| {
                let mut payloads = Vec::new();
                crate::utrace_dispatch::visit_normal_thread_events(
                    thread_id,
                    stream,
                    registry,
                    |event| {
                        if let Some(serials) = serials.as_deref_mut() {
                            serials
                                .note(event.serial.map(crate::utrace_dispatch::TraceSerial::raw));
                        }
                        if event.uid == metadata_uid {
                            payloads.push(event.data);
                        }
                        Ok(())
                    },
                )?;
                Ok::<_, TraceError>(payloads)
            })
            .collect::<Vec<_>>()
    };
    let mut payloads = Vec::new();
    for thread in per_thread {
        payloads.extend(thread?);
    }
    Ok(payloads)
}

#[cfg(test)]
mod tests {
    use crate::utrace::{
        CpuTimelineQuery, DashboardOptions, ProgressiveDashboardSession, TraceDashboard,
        build_cpu_timeline_index, dashboard, query_cpu_timeline_index,
    };
    use crate::utrace_test_trace::{B, Batch, TraceBuilder};

    /// (thread, spec id, metadata id, start) of every indexed interval.
    type Indexed = (u16, u32, Option<u32>, u64);

    fn indexed(source: &[u8], name: &str) -> Vec<Indexed> {
        let path = std::env::temp_dir().join(format!(
            "utrace-metadata-catalog-{}-{name}-{:?}.idx",
            std::process::id(),
            std::thread::current().id()
        ));
        build_cpu_timeline_index(source, &path, 1_000).expect("index");
        let result = query_cpu_timeline_index(
            &path,
            &CpuTimelineQuery {
                start_cycle: Some(0),
                end_cycle: Some(u64::MAX),
                limit: Some(1_000),
                ..CpuTimelineQuery::default()
            },
        )
        .expect("query");
        let _ = std::fs::remove_file(&path);
        let mut intervals = result
            .intervals
            .into_iter()
            .map(|interval| {
                (
                    interval.thread_id,
                    interval.spec_id,
                    interval.metadata_id,
                    interval.start_cycle - B,
                )
            })
            .collect::<Vec<_>>();
        intervals.sort_unstable();
        intervals
    }

    /// Resolved metadata scope counts per spec id.
    fn metadata_counts(dashboard: &TraceDashboard) -> Vec<(u32, u64)> {
        let metadata = &dashboard.cpu.metadata;
        assert_eq!(
            metadata.unresolved_scopes, 0,
            "every metadata scope resolves"
        );
        assert_eq!(metadata.resolved_scopes, metadata.scopes);
        let mut counts = metadata
            .top
            .iter()
            .map(|scope| (scope.spec_id, scope.count))
            .collect::<Vec<_>>();
        counts.sort_unstable();
        counts
    }

    /// The dashboard, the progressive session (which dispatches with a
    /// prepared serial origin and, with `utrace-parallel`, aggregates CPU
    /// batches in parallel) and the timeline index must agree.
    fn assert_every_path_resolves(
        source: &[u8],
        name: &str,
        counts: &[(u32, u64)],
        intervals: &[Indexed],
    ) {
        assert_eq!(metadata_counts(&dashboard(source).unwrap()), counts);
        let mut session = ProgressiveDashboardSession::new(DashboardOptions::default());
        session.push_chunk(source).unwrap();
        assert_eq!(metadata_counts(&session.finish().unwrap()), counts);
        assert_eq!(indexed(source, name), intervals);
    }

    #[test]
    fn metadata_defined_after_first_use_on_the_same_thread_resolves() {
        let mut trace = TraceBuilder::new();
        trace.batch(2, Batch::default().enter_metadata(B + 10, 77).leave(B + 20));
        trace.metadata(2, 77);
        assert_every_path_resolves(
            &trace.build(),
            "same-thread",
            &[(9, 1)],
            &[(2, 9, Some(77), 10)],
        );
    }

    #[test]
    fn metadata_defined_after_first_use_on_another_thread_resolves() {
        let mut trace = TraceBuilder::new();
        // Thread 2's leading batch is dispatched before the serial merge
        // reaches thread 3's metadata, which follows a synced event.
        trace.batch(2, Batch::default().enter_metadata(B + 10, 77).leave(B + 20));
        trace.counter(3, B + 5, 1);
        trace.metadata(3, 77);
        trace.batch(3, Batch::default().enter_metadata(B + 30, 77).leave(B + 40));
        assert_every_path_resolves(
            &trace.build(),
            "cross-thread",
            &[(9, 2)],
            &[(2, 9, Some(77), 10), (3, 9, Some(77), 30)],
        );
    }

    #[test]
    fn redefined_metadata_follows_dispatch_order_and_falls_back_to_the_first_definition() {
        let mut trace = TraceBuilder::new();
        // Dispatch order: use 1, define 77 as spec 9, serial 0, use 2,
        // serial 1, redefine 77 as spec 5, serial 2, use 3.
        trace.metadata_for_spec(3, 77, 9);
        trace.batch(2, Batch::default().enter_metadata(B + 10, 77).leave(B + 20));
        trace.counter(2, B + 25, 1);
        trace.batch(2, Batch::default().enter_metadata(B + 30, 77).leave(B + 40));
        trace.counter(3, B + 45, 2);
        trace.metadata_for_spec(3, 77, 5);
        trace.counter(2, B + 48, 3);
        trace.batch(2, Batch::default().enter_metadata(B + 50, 77).leave(B + 60));
        assert_every_path_resolves(
            &trace.build(),
            "redefined",
            &[(5, 1), (9, 2)],
            &[
                (2, 5, Some(77), 50),
                (2, 9, Some(77), 10),
                (2, 9, Some(77), 30),
            ],
        );
    }
}
