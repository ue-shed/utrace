//! `uasset utrace index` end to end on a committed tiny trace.
#![cfg(feature = "utrace")]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const COMPARISON_WORK: &str = include_str!("fixtures/tiny/comparison-work.utrace.hex");
const NORMAL_PROLOGUE_WORK: &str = include_str!("fixtures/tiny/normal-prologue-work.utrace.hex");

fn fixture_bytes(hex: &str) -> Vec<u8> {
    let digits = hex
        .lines()
        .flat_map(|line| line.split_once('#').map_or(line, |(hex, _)| hex).chars())
        .filter(|ch| !ch.is_whitespace())
        .map(|ch| ch.to_digit(16).expect("hex digit") as u8)
        .collect::<Vec<_>>();
    digits
        .chunks_exact(2)
        .map(|pair| (pair[0] << 4) | pair[1])
        .collect()
}

fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("utrace-index-cli-{}-{}", std::process::id(), name));
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn uasset(arguments: &[&str]) -> (i32, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_uasset"))
        .args(arguments)
        .output()
        .expect("uasset runs");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn json(arguments: &[&str]) -> Value {
    let (code, stdout, stderr) = uasset(arguments);
    assert_eq!(code, 0, "{arguments:?}: {stderr}");
    serde_json::from_str(&stdout).expect("JSON output")
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn builds_queries_and_detects_stale_or_damaged_indexes() {
    let directory = scratch("roundtrip");
    let trace = directory.join("work.utrace");
    std::fs::write(&trace, fixture_bytes(COMPARISON_WORK)).unwrap();
    let trace_arg = path(&trace);

    // The first query on a trace builds its index and says so on stderr.
    let (code, stdout, stderr) =
        uasset(&["utrace", "index", "info", trace_arg, "--format", "json"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stderr.contains("building index"), "{stderr}");
    let info: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(info["result"]["format_version"], 3);
    assert_eq!(info["result"]["blob_codec"], "deflate");
    assert_eq!(info["result"]["scope_row_cap"], 0);
    assert_eq!(info["built"]["reason"]["kind"], "missing");
    assert_eq!(info["source_check"]["mode"], "sampled");
    assert_eq!(info["io"]["query"]["requests"], 0);
    let index = directory.join("work.utrace.utidx");
    assert!(index.is_file());
    // The next one reuses it silently.
    let (code, _, stderr) = uasset(&["utrace", "index", "frames", trace_arg]);
    assert_eq!(code, 0);
    assert!(stderr.is_empty(), "{stderr}");

    let explicit = directory.join("explicit.utidx");
    let built = json(&[
        "utrace",
        "index",
        "build",
        trace_arg,
        "-o",
        path(&explicit),
        "--format",
        "json",
    ]);
    assert_eq!(built["result"]["completed_scope_count"], 3);
    assert_eq!(built["result"]["dashboard_interval_count"], 3);

    let frame = json(&[
        "utrace",
        "index",
        "intervals",
        trace_arg,
        "--frame",
        "1",
        "--format",
        "json",
    ]);
    assert_eq!(frame["result"]["interval_count"], 1);
    assert_eq!(frame["result"]["intervals"][0]["name"], "Work");

    let instances = json(&[
        "utrace",
        "index",
        "instances",
        trace_arg,
        "--scope",
        "Work",
        "--limit",
        "2",
        "--format",
        "json",
    ]);
    assert_eq!(instances["result"]["instance_count"], 3);
    assert_eq!(instances["result"]["truncated"], true);
    assert_eq!(
        instances["result"]["instances"].as_array().unwrap().len(),
        2
    );

    let callers = json(&[
        "utrace",
        "index",
        "callers",
        path(&index),
        "--scope",
        "Work",
        "--format",
        "json",
    ]);
    assert_eq!(callers["result"]["instance_count"], 3);

    let tree = json(&[
        "utrace",
        "index",
        "tree",
        trace_arg,
        "--longest-frame",
        "--format",
        "json",
    ]);
    assert_eq!(tree["result"]["thread_name"], "GameThread");
    assert_eq!(tree["result"]["roots"][0]["name"], "Work");

    let timers = json(&[
        "utrace",
        "index",
        "timers",
        trace_arg,
        "--start-ms",
        "0",
        "--end-ms",
        "1000",
        "--format",
        "json",
    ]);
    assert_eq!(timers["result"]["interval_count"], 3);

    let (code, stdout, _) = uasset(&["utrace", "index", "verify", trace_arg, "--scope", "Work"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("PASSED"));

    for command in ["digest", "dashboard", "inventory"] {
        let (code, stdout, stderr) = uasset(&["utrace", "index", command, trace_arg]);
        assert_eq!(code, 0, "{command}: {stderr}");
        let _: Value = serde_json::from_str(&stdout).unwrap();
    }
    // Findings come from the embedded digest, as text and as JSON.
    let (code, stdout, stderr) = uasset(&["utrace", "index", "findings", trace_arg]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.starts_with("findings ("), "{stdout}");
    let (code, stdout, stderr) =
        uasset(&["utrace", "index", "findings", trace_arg, "--format", "json"]);
    assert_eq!(code, 0, "{stderr}");
    let findings: Value = serde_json::from_str(&stdout).unwrap();
    assert!(findings["findings"].is_array(), "{stdout}");
    let overview = json(&["utrace", "index", "overview", trace_arg, "--format", "json"]);
    assert_eq!(overview["result"]["interval_count"], 3);

    // A different trace at the same path: the trace target is rebuilt ...
    std::fs::write(&trace, fixture_bytes(NORMAL_PROLOGUE_WORK)).unwrap();
    let (code, _, stderr) = uasset(&["utrace", "index", "frames", trace_arg]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stderr.contains("stale"), "{stderr}");
    // ... but an explicit index is never rebuilt: exit code 8.
    let (code, _, stderr) = uasset(&[
        "utrace",
        "index",
        "frames",
        trace_arg,
        "--index",
        path(&explicit),
        "--format",
        "json",
    ]);
    assert_eq!(code, 8, "{stderr}");
    let error: Value = serde_json::from_str(&stderr).unwrap();
    assert_eq!(error["kind"], "stale");
    // The index alone still answers when no source check is wanted.
    let (code, _, _) = uasset(&[
        "utrace",
        "index",
        "frames",
        path(&index),
        "--source-check",
        "none",
    ]);
    assert_eq!(code, 0);

    // A damaged index fails cleanly.
    let mut damaged = std::fs::read(&index).unwrap();
    let length = damaged.len();
    damaged.truncate(length - 5);
    std::fs::write(&index, &damaged).unwrap();
    let (code, _, stderr) = uasset(&[
        "utrace",
        "index",
        "info",
        path(&index),
        "--source-check",
        "none",
        "--format",
        "json",
    ]);
    assert_eq!(code, 2, "{stderr}");
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn build_options_control_codec_rows_and_dashboard() {
    let directory = scratch("build-options");
    let trace = directory.join("work.utrace");
    std::fs::write(&trace, fixture_bytes(COMPARISON_WORK)).unwrap();
    for (codec, dashboard, expected_codec) in [
        (&["--codec", "lz4"][..], "--slim-dashboard", "lz4"),
        (&["--codec", "none"][..], "--no-dashboard", "raw"),
        (&["--no-compress"][..], "--no-dashboard", "raw"),
    ] {
        let index = directory.join("work.utidx");
        let mut args = vec![
            "utrace",
            "index",
            "build",
            path(&trace),
            "-o",
            path(&index),
            "--row-cap",
            "3",
            dashboard,
            "--format",
            "json",
        ];
        args.extend_from_slice(codec);
        let built = json(&args);
        assert_eq!(built["result"]["instance_rows"], 3);
        let info = json(&["utrace", "index", "info", path(&index), "--format", "json"]);
        assert_eq!(info["result"]["blob_codec"], expected_codec);
        let (code, stdout, stderr) = uasset(&["utrace", "index", "dashboard", path(&index)]);
        if dashboard == "--slim-dashboard" {
            assert_eq!(code, 0, "{stderr}");
            let body: Value = serde_json::from_str(&stdout).unwrap();
            for key in ["specs", "scopes", "threads"] {
                assert_eq!(body["cpu"][key].as_array().unwrap().len(), 0);
            }
            assert_eq!(body["cpu"]["batches"]["intervals"], 3);
        } else {
            assert_ne!(code, 0);
            assert!(stderr.contains("has no dashboard section"), "{stderr}");
        }
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn lossy_build_flags_elide_short_scopes_and_verify() {
    let directory = scratch("lossy");
    let trace = directory.join("work.utrace");
    std::fs::write(&trace, fixture_bytes(COMPARISON_WORK)).unwrap();
    let index = directory.join("work.utidx");
    // The trace clock is 1 MHz and each `Work` call lasts 100 ms.
    let built = json(&[
        "utrace",
        "index",
        "build",
        path(&trace),
        "-o",
        path(&index),
        "--min-scope-us=150000",
        "--time-resolution-us",
        "2.4",
        "--format",
        "json",
    ]);
    assert_eq!(built["result"]["elided_scope_count"], 3);
    let info = json(&["utrace", "index", "info", path(&index), "--format", "json"]);
    assert_eq!(info["result"]["cycle_quantum"], 2);
    assert_eq!(info["result"]["scope_elision"]["min_cycles"], 150_000);
    assert_eq!(info["result"]["scope_elision"]["elided_scope_count"], 3);
    let (code, stdout, stderr) = uasset(&["utrace", "index", "info", path(&index)]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains("lossy detail: scopes under 150000 us elided (3 scopes)"),
        "{stdout}"
    );
    assert!(!stdout.contains("detail: exact"), "{stdout}");
    assert!(stdout.contains("ElisionSummaries"), "{stdout}");
    // Every scope of the only thread was elided, so no stored page is left
    // to carry an elision summary: range timer statistics cannot add them
    // back (the whole-capture scope totals below still count them).
    let timers = json(&[
        "utrace",
        "index",
        "timers",
        path(&index),
        "--start-ms",
        "0",
        "--end-ms",
        "100000",
        "--format",
        "json",
    ]);
    assert!(timers["result"].get("approximate").is_none());
    assert_eq!(timers["result"]["distinct_timer_count"], 0);
    let instances = json(&[
        "utrace",
        "index",
        "instances",
        path(&index),
        "--scope",
        "Work",
        "--format",
        "json",
    ]);
    assert_eq!(instances["result"]["instance_count"], 0);
    assert_eq!(instances["result"]["scope"]["elided_instance_count"], 3);
    assert_eq!(
        instances["result"]["scope"]["elided_duration_cycles"],
        300_000
    );
    let (code, stdout, stderr) = uasset(&[
        "utrace",
        "index",
        "callers",
        path(&index),
        "--scope",
        "Work",
    ]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains("3 more under the minimum elided"),
        "{stdout}"
    );
    // An exact build of the same trace records no reduction.
    let exact = directory.join("exact.utidx");
    let _ = json(&[
        "utrace",
        "index",
        "build",
        path(&trace),
        "-o",
        path(&exact),
        "--format",
        "json",
    ]);
    let info = json(&["utrace", "index", "info", path(&exact), "--format", "json"]);
    assert!(info["result"].get("cycle_quantum").is_none());
    assert!(info["result"].get("scope_elision").is_none());
    let (code, stdout, stderr) = uasset(&["utrace", "index", "info", path(&exact)]);
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("detail: exact"), "{stdout}");
    assert!(!stdout.contains("ElisionSummaries"), "{stdout}");
    let (code, stdout, stderr) = uasset(&[
        "utrace",
        "index",
        "verify",
        path(&trace),
        "--min-scope-us",
        "150000",
        "--time-resolution-us",
        "2",
        "--scope",
        "Work",
    ]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(stdout.contains("PASSED"), "{stdout}");
    assert!(stdout.contains("elided scope counts"), "{stdout}");
    assert!(stdout.contains("dropped counts summed"), "{stdout}");
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn rejects_invalid_lossy_build_flags() {
    for value in ["0", "-1", "nan", "inf", "abc", "0.0000001"] {
        for flag in ["--min-scope-us", "--time-resolution-us"] {
            let (code, _, stderr) = uasset(&["utrace", "index", "build", "x.utrace", flag, value]);
            assert_eq!(code, 64, "{flag} {value}");
            assert!(stderr.contains(flag), "{flag} {value}: {stderr}");
        }
    }
    let (code, _, stderr) = uasset(&[
        "utrace",
        "index",
        "timers",
        "x.utrace",
        "--longest-frame",
        "--min-scope-us",
        "5",
    ]);
    assert_eq!(code, 64);
    assert!(stderr.contains("unknown utrace index option"), "{stderr}");
}

#[test]
fn rejects_incomplete_index_commands() {
    for (arguments, message) in [
        (vec!["utrace", "index"], "requires a command"),
        (
            vec!["utrace", "index", "intervals", "x.utrace"],
            "requires a range",
        ),
        (
            vec!["utrace", "index", "instances", "x.utrace"],
            "requires --scope",
        ),
        (
            vec!["utrace", "index", "timers", "x", "--start-cycle", "1"],
            "give both",
        ),
        (
            vec!["utrace", "index", "timers", "x", "--window", "12"],
            "--window expects",
        ),
    ] {
        let (code, _, stderr) = uasset(&arguments);
        assert_eq!(code, 64, "{arguments:?}");
        assert!(stderr.contains(message), "{arguments:?}: {stderr}");
    }
    let (code, stdout, _) = uasset(&["utrace", "index", "findings", "--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("findings <target>"));
    let (code, stdout, _) = uasset(&["utrace", "index", "--help"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("just works"));
}
