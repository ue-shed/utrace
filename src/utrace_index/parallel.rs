//! Minimal scoped work sharing for index builds, without extra dependencies.

use std::sync::atomic::{AtomicUsize, Ordering};

/// Worker threads for a build: the machine's parallelism, at most 8.
pub(crate) fn workers() -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .clamp(1, 8)
}

/// Apply `work` to every item on up to `workers` threads; results keep the
/// input order. Items are handed out one at a time, so uneven items balance.
pub(crate) fn map<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    work: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    if workers <= 1 || items.len() <= 1 {
        return items.iter().map(work).collect();
    }
    let next = AtomicUsize::new(0);
    let mut results = (0..items.len()).map(|_| None).collect::<Vec<_>>();
    std::thread::scope(|scope| {
        let handles = (0..workers.min(items.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else {
                            break;
                        };
                        local.push((index, work(item)));
                    }
                    local
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            let local = handle
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            for (index, result) in local {
                results[index] = Some(result);
            }
        }
    });
    results
        .into_iter()
        .map(|result| result.expect("every item was processed"))
        .collect()
}
