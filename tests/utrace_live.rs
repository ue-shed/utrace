#![cfg(feature = "utrace")]

use utrace_parser::utrace::{
    self, CpuTimelineQuery, CpuTimerStatsQuery, DashboardOptions, ProgressiveDashboardSession,
};

fn capture() -> Vec<u8> {
    let hex: String = include_str!("fixtures/tiny/normal-prologue-work.utrace.hex")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect();
    assert!(!hex.is_empty());
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn normal_session_metadata_and_live_queries_match_finished_analysis() {
    let bytes = capture();
    let inspected = utrace::inspect(&bytes).unwrap();
    assert_eq!(inspected.prologue.unwrap().cycle_frequency, 1_000_000);
    assert_eq!(inspected.thread_info[0].name, "GameThread");
    for chunk_size in [1, 7, 257, 1024] {
        let mut session =
            ProgressiveDashboardSession::new_with_eager_cpu_timeline(DashboardOptions::default());
        for chunk in bytes.chunks(chunk_size) {
            session.push_chunk(chunk).unwrap();
        }
        let (_, bootstrap) = session.bootstrap(Some(bytes.len() as u64)).unwrap();
        assert_eq!(bootstrap.prologue.unwrap().cycle_frequency, 1_000_000);
        assert_eq!(bootstrap.thread_info[0].name, "GameThread");
        let query = CpuTimelineQuery {
            start_cycle: Some(50_100),
            end_cycle: Some(250_100),
            ..Default::default()
        };
        let live = session.query_live_timeline(&query).unwrap();
        assert_eq!(live.intervals.len(), 3);
        assert_eq!(live.intervals[0].name, "Work");
        assert_eq!(live.duration_seconds, Some(0.2));
        let timers = CpuTimerStatsQuery {
            start_cycle: query.start_cycle,
            end_cycle: query.end_cycle,
            ..Default::default()
        };
        let live_timers = session.query_live_timers(&timers).unwrap();
        assert_eq!(live_timers.timers[0].clipped_inclusive_seconds, Some(0.2));
        let (dashboard, _, index, _) = session
            .finish_with_inventory_and_monotonic_timeline_index()
            .unwrap();
        assert_eq!(dashboard.prologue.unwrap().cycle_frequency, 1_000_000);
        assert!(
            dashboard
                .frame_timing
                .unwrap()
                .frames
                .iter()
                .all(|f| f.duration_seconds == Some(0.1))
        );
        assert_eq!(index.query(&query).unwrap().intervals, live.intervals);
        assert_eq!(
            index.aggregate_timers(&timers).unwrap().timers,
            live_timers.timers
        );
    }
}
