use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use uasset_parser::{Package, PackageErrorKind, PackageSummary};
#[cfg(feature = "utrace")]
use utrace_parser::utrace::{self, TraceErrorKind};

const MINIMAL_CURRENT_SUMMARY: &str =
    include_str!("fixtures/tiny/minimal-current-summary.uasset.hex");
#[cfg(feature = "utrace")]
const MINIMAL_PROLOGUE_TRACE: &str = include_str!("fixtures/tiny/minimal-prologue.utrace.hex");

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_uasset"))
}

fn fixture_bytes(hex: &str) -> Vec<u8> {
    let digits = hex
        .lines()
        .flat_map(|line| line.split_once('#').map_or(line, |(hex, _)| hex).chars())
        .filter(|ch| !ch.is_whitespace())
        .map(|ch| {
            ch.to_digit(16)
                .unwrap_or_else(|| panic!("fixture contains non-hex character {ch:?}"))
        })
        .collect::<Vec<_>>();
    assert_eq!(digits.len() % 2, 0, "fixture hex must contain whole bytes");
    digits
        .chunks_exact(2)
        .map(|byte| ((byte[0] << 4) | byte[1]) as u8)
        .collect()
}

fn temp_fixture_path(extension: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before UNIX_EPOCH")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "uasset-parser-tiny-corpus-{}-{nonce}.{extension}",
        std::process::id()
    ))
}

#[test]
fn committed_minimal_package_fixture_parses() {
    let bytes = fixture_bytes(MINIMAL_CURRENT_SUMMARY);

    let summary = PackageSummary::parse(&bytes).expect("summary parses");
    assert_eq!(summary.versions.legacy_file_version, -9);
    assert_eq!(summary.versions.ue4, 522);
    assert_eq!(summary.versions.ue5, 1018);
    assert_eq!(summary.total_header_size as usize, bytes.len());
    assert_eq!(summary.names.count, 0);
    assert_eq!(summary.imports.count, 0);
    assert_eq!(summary.exports.count, 0);

    let package = Package::parse(&bytes).expect("package parses");
    assert!(package.names.is_empty());
    assert!(package.imports.is_empty());
    assert!(package.exports.is_empty());
}

#[test]
fn package_parse_rejects_corrupt_and_truncated_minimal_fixture() {
    let bytes = fixture_bytes(MINIMAL_CURRENT_SUMMARY);

    let truncated = &bytes[..bytes.len() - 1];
    let error = Package::parse(truncated).expect_err("truncated package must fail");
    assert_eq!(error.kind(), PackageErrorKind::MalformedData);
    assert!(!error.path().is_empty());

    let mut corrupt = bytes;
    corrupt[0] ^= 0xff;
    let error = Package::parse(&corrupt).expect_err("corrupt package magic must fail");
    assert_eq!(error.kind(), PackageErrorKind::UnsupportedFormat);
    assert_eq!(error.path(), "Summary.Tag");
}

#[test]
fn cli_inspects_committed_minimal_package_fixture() {
    let path = temp_fixture_path("uasset");
    std::fs::write(&path, fixture_bytes(MINIMAL_CURRENT_SUMMARY)).unwrap();

    let output = binary()
        .args(["inspect", path.to_str().unwrap(), "--format=json"])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());

    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schema_version"], 6);
    assert_eq!(json["status"], "ok");
    assert_eq!(json["package"]["version"]["ue5"], 1018);
    assert_eq!(json["package"]["names"]["count"], 0);
    assert_eq!(json["package"]["exports"]["count"], 0);
    assert_eq!(json["assets"].as_array().unwrap().len(), 0);
}

#[cfg(feature = "utrace")]
#[test]
fn cli_inspects_committed_minimal_utrace_fixture() {
    let path = temp_fixture_path("utrace");
    std::fs::write(&path, fixture_bytes(MINIMAL_PROLOGUE_TRACE)).unwrap();

    let output = binary()
        .args(["utrace", "inspect", path.to_str().unwrap(), "--format=json"])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());

    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schema_version"], 2);
    assert_eq!(json["status"], "ok");
    assert_eq!(json["trace"]["prologue"]["start_cycle"], 100);
    assert_eq!(json["trace"]["prologue"]["cycle_frequency"], 1_000_000);
    assert_eq!(json["trace"]["thread_info"][0]["thread_id"], 2);
    assert_eq!(json["trace"]["thread_info"][0]["name"], "GameThread");
}

#[cfg(feature = "utrace")]
#[test]
fn utrace_inspect_rejects_corrupt_and_truncated_minimal_fixture() {
    let bytes = fixture_bytes(MINIMAL_PROLOGUE_TRACE);

    let truncated = &bytes[..bytes.len() - 1];
    let error = utrace::inspect(truncated).expect_err("truncated trace must fail");
    assert_eq!(error.kind(), TraceErrorKind::MalformedData);
    assert!(!error.path().is_empty());

    let mut corrupt = bytes;
    corrupt[0] ^= 0xff;
    let error = utrace::inspect(&corrupt).expect_err("corrupt trace magic must fail");
    assert_eq!(error.kind(), TraceErrorKind::MalformedData);
    assert_eq!(error.path(), "Header.Magic");
}

#[cfg(feature = "utrace")]
const COMPARISON_WORK_TRACE: &str = include_str!("fixtures/tiny/comparison-work.utrace.hex");

#[cfg(feature = "utrace")]
fn digest_tiny(
    start: Option<utrace_parser::utrace_digest::RangeBoundRequest>,
    end: Option<utrace_parser::utrace_digest::RangeBoundRequest>,
) -> utrace_parser::utrace_digest::TraceDigest {
    let options = utrace_parser::utrace_digest::DigestOptions {
        start,
        end,
        ..Default::default()
    };
    utrace_parser::utrace_digest::digest(&fixture_bytes(COMPARISON_WORK_TRACE), &options)
        .expect("tiny trace digests")
}

#[cfg(feature = "utrace")]
#[test]
fn digest_of_tiny_trace_covers_frames_scopes_and_windows() {
    use utrace_parser::utrace_digest::{RangeBound, ThreadRole, WindowReason};

    let digest = digest_tiny(None, None);
    assert_eq!(digest.schema, "utrace-digest");
    assert_eq!(digest.capture.cycle_frequency, 1_000_000);
    assert_eq!(
        digest.range.start,
        RangeBound::FirstGameFrameBegin { cycle: 100 }
    );
    assert_eq!(
        digest.range.end,
        RangeBound::LastGameFrameEnd { cycle: 300_100 }
    );
    assert_eq!(digest.frames.count, 3);
    assert_eq!(digest.frames.duration_ms, vec![100.0; 3]);
    assert_eq!(digest.regimes.regimes.len(), 1);

    let game = &digest.threads[0];
    assert_eq!(
        (game.thread.as_str(), game.role),
        ("GameThread", ThreadRole::Game)
    );
    assert!(
        game.regimes.is_empty(),
        "one regime repeats the range table"
    );
    let work = &game.range.rows[0];
    assert_eq!((work.name.as_str(), work.calls), ("Work", 3));
    assert_eq!((work.incl_ms, work.self_ms), (300.0, 300.0));
    assert_eq!(work.self_ms_per_frame, Some(100.0));
    assert!(game.range.remainder.is_none());

    // All three picks land on frame 0 and merge into one window that runs
    // through the following frame.
    assert_eq!(digest.windows.len(), 1);
    let window = &digest.windows[0];
    assert_eq!(window.window, "100:200100");
    assert!(window.includes_following_frame);
    assert!(matches!(
        window.reasons.as_slice(),
        [
            WindowReason::RegimeRepresentative { .. },
            WindowReason::WorstFrame { .. },
            WindowReason::NearP95 { .. }
        ]
    ));
    let tree = &digest.call_trees[0];
    assert_eq!((tree.thread.as_str(), tree.nodes.len()), ("GameThread", 1));
}

#[cfg(feature = "utrace")]
#[test]
fn digest_clips_scope_time_to_an_explicit_range() {
    use utrace_parser::utrace_digest::RangeBoundRequest;

    // [50100, 300100): half of the first Work scope, then two whole ones.
    let digest = digest_tiny(
        Some(RangeBoundRequest::Cycle(50_100)),
        Some(RangeBoundRequest::Cycle(300_100)),
    );
    assert_eq!(digest.frames.count, 2, "only frames fully inside the range");
    let work = &digest.threads[0].range.rows[0];
    assert_eq!(work.calls, 2, "calls are counted where the scope began");
    assert_eq!(work.incl_ms, 250.0);
    assert_eq!(work.self_ms, 250.0);
    assert_eq!(digest.range.duration_ms, 250.0);
}

#[cfg(feature = "utrace")]
#[test]
fn digest_cli_rejects_empty_and_conflicting_ranges() {
    let path = temp_fixture_path("utrace");
    std::fs::write(&path, fixture_bytes(COMPARISON_WORK_TRACE)).unwrap();
    let run = |arguments: &[&str]| {
        let mut command = binary();
        command.args(["utrace", "digest", path.to_str().unwrap()]);
        command.args(arguments);
        command.output().unwrap()
    };
    let empty = run(&[
        "--start-cycle",
        "500",
        "--end-cycle",
        "500",
        "--format",
        "json",
    ]);
    let missing = run(&["--from-bookmark", "Measuring"]);
    let conflicting = run(&["--start-cycle", "1", "--from-bookmark", "Measuring"]);
    let ok = run(&["--format=json", "--top=3"]);
    let _ = std::fs::remove_file(&path);

    assert_eq!(empty.status.code(), Some(64));
    let error: Value = serde_json::from_slice(&empty.stderr).unwrap();
    assert_eq!(error["kind"], "range");
    assert_eq!(missing.status.code(), Some(64));
    assert_eq!(conflicting.status.code(), Some(64));
    assert_eq!(ok.status.code(), Some(0));
    let json: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(json["schema"], "utrace-digest");
    assert_eq!(json["windows"][0]["window"], "100:200100");
}

#[cfg(feature = "utrace")]
#[test]
fn cli_slices_committed_comparison_fixture_to_one_frame() {
    let input = temp_fixture_path("utrace");
    let output = temp_fixture_path("slice.utrace");
    std::fs::write(&input, fixture_bytes(COMPARISON_WORK_TRACE)).unwrap();

    // The fixture has three 100 ms frames and Work scopes over [100, 300100);
    // this window sits inside the middle one.
    let result = binary()
        .args([
            "utrace",
            "slice",
            input.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
            "--window",
            "150000:160000",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    let sliced = std::fs::read(&output);
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&output);
    assert_eq!(
        result.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let json: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(json["status"], "ok");
    assert_eq!(json["report"]["cpu"]["scopes_kept"], 1);
    assert_eq!(json["report"]["cpu"]["scopes_dropped"], 2);

    let sliced = sliced.expect("slice was written");
    let dashboard = utrace::dashboard(&sliced).expect("slice opens");
    // This fixture writes its frame markers to the important stream, which a
    // slice keeps whole.
    let full = utrace::dashboard(&fixture_bytes(COMPARISON_WORK_TRACE)).unwrap();
    assert_eq!(dashboard.frames, full.frames);
    assert_eq!(dashboard.cpu.batches.intervals, 1);

    let rejected = binary()
        .args([
            "utrace", "slice", "x.utrace", "--output", "y", "--window", "5:5",
        ])
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(64));
}
