//! Edge cases in windowed and lossy indexes raised in review of the v3 format.

use super::*;

/// Thread 1: an instance left open on a thread that goes idle is listed by
/// ranged queries after the thread's last event, from rows and from pages.
#[test]
fn open_instance_after_the_threads_last_event_is_listed_from_postings() {
    let timeline = index_from_events(
        &[(1, "open")],
        &[
            (2, 10, Some(CpuTimerRef::Spec(1))),
            (3, 20, Some(CpuTimerRef::Spec(1))),
            (3, 50, None),
        ],
        b"open-after-last-event",
    );
    let paged = write(&timeline, Codec::Deflate);
    let rows = write_with(
        &timeline,
        BuildOptions {
            scope_row_cap: 1_000,
            ..BuildOptions::default()
        },
        None,
    );
    let (paged, rows) = (open(&paged), open(&rows));
    for range in [
        CycleRange::new(25, 35),
        CycleRange::new(5, 15),
        CycleRange::new(45, 50),
    ] {
        for thread_id in [None, Some(2)] {
            let query = InstanceQuery {
                scope: ScopeSelector::Name("open".into()),
                range: Some(range),
                thread_id,
                limit: 10,
                max_ancestors: 8,
            };
            let left = rows.instances(&query).unwrap();
            let right = paged.instances(&query).unwrap();
            assert!(
                left.instances
                    .iter()
                    .any(|instance| instance.thread_id == 2),
                "{range:?} {thread_id:?}"
            );
            assert_eq!(left.instances, right.instances, "{range:?} {thread_id:?}");
            assert_eq!(left.instance_count, right.instance_count);
            assert_eq!(left.total_duration_cycles, right.total_duration_cycles);
            let butterfly = ButterflyQuery {
                scope: ScopeSelector::Name("open".into()),
                range: Some(range),
                thread_id,
                limit: 10,
            };
            let left = rows.butterfly(&butterfly).unwrap();
            let right = paged.butterfly(&butterfly).unwrap();
            assert_eq!(left.instance_count, right.instance_count, "{range:?}");
            assert_eq!(left.inclusive_cycles, right.inclusive_cycles, "{range:?}");
        }
    }
}
