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
    use utrace_parser::utrace_digest::{
        FindingDetail, RangeBound, RowEvidence, Severity, ThreadRole, WindowReason,
    };

    let digest = digest_tiny(None, None);
    assert_eq!(digest.schema, "utrace-digest");
    assert_eq!(digest.schema_version, 2);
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

    // One scope holds all of the game thread's self time: the only finding.
    let findings = &digest.findings.findings;
    assert_eq!(findings.len(), 1, "{findings:#?}");
    assert_eq!(findings[0].severity, Severity::High);
    match &findings[0].detail {
        FindingDetail::DominantScope {
            thread,
            scope,
            share_of_traced,
            ..
        } => assert_eq!(
            (thread.as_str(), scope.as_str(), *share_of_traced),
            ("GameThread", "Work", 1.0)
        ),
        other => panic!("unexpected finding {other:?}"),
    }
    assert_eq!(findings[0].look.window, "100:300100");
    // No worker threads: the all-workers table is empty but present.
    assert!(digest.workers.all_workers.range.rows.is_empty());
    assert_eq!(
        digest.workers.all_workers.range.evidence,
        RowEvidence::Exact
    );
}

#[cfg(feature = "utrace")]
#[test]
fn digest_complete_rows_and_diff_cli_on_the_tiny_trace() {
    let input = temp_fixture_path("utrace");
    let digest_path = temp_fixture_path("digest.json");
    let old_path = temp_fixture_path("old-digest.json");
    std::fs::write(&input, fixture_bytes(COMPARISON_WORK_TRACE)).unwrap();
    let digest = binary()
        .args(["utrace", "digest", input.to_str().unwrap()])
        .args(["--rows", "complete", "--format", "json"])
        .output()
        .unwrap();
    std::fs::write(&digest_path, &digest.stdout).unwrap();
    let mut old: Value = serde_json::from_slice(&digest.stdout).unwrap();
    old["schema_version"] = Value::from(1);
    std::fs::write(&old_path, serde_json::to_vec(&old).unwrap()).unwrap();
    let diff = |arguments: &[&str]| {
        binary()
            .args(["utrace", "diff"])
            .args(arguments)
            .output()
            .unwrap()
    };
    let digest_arg = digest_path.to_str().unwrap();
    let json = diff(&[digest_arg, digest_arg, "--format", "json"]);
    let text = diff(&[digest_arg, digest_arg]);
    let incompatible = diff(&[old_path.to_str().unwrap(), digest_arg, "--format", "json"]);
    let usage = diff(&[digest_arg]);
    let bad_rows = binary()
        .args(["utrace", "digest", input.to_str().unwrap(), "--rows", "all"])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&digest_path);
    let _ = std::fs::remove_file(&old_path);

    assert_eq!(digest.status.code(), Some(0));
    let digest: Value = serde_json::from_slice(&digest.stdout).unwrap();
    let game = &digest["threads"][0]["range"];
    assert_eq!(game["rows"][0]["name"], "Work");
    assert_eq!(game["evidence"]["grade"], "exact");

    assert_eq!(
        json.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&json.stderr)
    );
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["schema"], "utrace-digest-diff");
    assert_eq!(json["compared"], "whole_range");
    assert_eq!(json["frame_time"]["material"], false);
    assert_eq!(json["frame_time"]["p99_delta_ms"], 0.0);
    let attribution = &json["comparison"]["attribution"];
    assert_eq!(attribution["thread"], "GameThread");
    assert_eq!(attribution["scopes"].as_array().unwrap().len(), 0);
    assert_eq!(attribution["frame_change_ms"], 0.0);
    assert_eq!(
        json["comparison"]["other_threads"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        json["comparison"]["call_changes"].as_array().unwrap().len(),
        0
    );
    assert_eq!(
        json["comparison"]["not_comparable"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    assert_eq!(text.status.code(), Some(0));
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("no material p99 change"), "{text}");
    assert!(text.contains("not a significance test"), "{text}");

    assert_eq!(incompatible.status.code(), Some(3));
    let error: Value = serde_json::from_slice(&incompatible.stderr).unwrap();
    assert_eq!(error["kind"], "incompatible");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("schema version 1")
    );
    assert_eq!(usage.status.code(), Some(64));
    assert_eq!(bad_rows.status.code(), Some(64));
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

#[cfg(feature = "utrace")]
fn tiny_bundle() -> utrace_parser::utrace_bundle::RunBundle {
    utrace_parser::utrace_bundle::build_bundle(
        &fixture_bytes(COMPARISON_WORK_TRACE),
        &utrace_parser::utrace_bundle::BundleOptions {
            digest: Default::default(),
            packet_compression: Default::default(),
            source_name: "fixtures/comparison-work.utrace".to_owned(),
        },
    )
    .expect("tiny trace bundles")
}

#[cfg(feature = "utrace")]
#[test]
fn bundle_matches_separate_digest_and_slice_runs() {
    use utrace_parser::utrace_slice::{SliceOptions, SliceWindow, slice_trace};

    let source = fixture_bytes(COMPARISON_WORK_TRACE);
    let bundle = tiny_bundle();
    let digest =
        utrace_parser::utrace_digest::digest(&source, &Default::default()).expect("digest");
    let mut digest_json = serde_json::to_vec(&digest).unwrap();
    digest_json.push(b'\n');
    // Byte-identical to `uasset utrace digest --format json`.
    assert_eq!(bundle.digest_json, digest_json);
    let slice = slice_trace(
        &source,
        &SliceOptions {
            windows: digest
                .windows
                .iter()
                .map(|window| SliceWindow {
                    start_cycle: window.start_cycle,
                    end_cycle: window.end_cycle,
                })
                .collect(),
            ..Default::default()
        },
    )
    .expect("slice");
    assert_eq!(bundle.slice, slice.bytes);

    let manifest = &bundle.manifest;
    assert_eq!(manifest.schema, "utrace-run-bundle");
    assert_eq!(manifest.schema_version, 1);
    assert_eq!(manifest.source.file_name, "comparison-work.utrace");
    assert_eq!(manifest.source.bytes, source.len() as u64);
    assert_eq!(
        manifest.source.fingerprint,
        format!(
            "fnv1a64:{:016x}",
            utrace::SourceIdentity::from_bytes(&source).fingerprint
        )
    );
    assert_eq!(manifest.windows, digest.windows);
    assert_eq!(manifest.range, digest.range);
    assert_eq!(manifest.cycle_frequency, 1_000_000);
    assert_eq!(manifest.files.digest.bytes, digest_json.len() as u64);
    assert_eq!(manifest.files.slice.bytes, slice.bytes.len() as u64);
    assert_eq!(
        manifest.files.slice.fingerprint,
        format!(
            "fnv1a64:{:016x}",
            utrace::SourceIdentity::from_bytes(&slice.bytes).fingerprint
        )
    );
    assert_eq!(manifest.slice.kept_windows, slice.report.windows);
    assert_eq!(manifest.slice.kept_ms, 200.0);
    assert_eq!(manifest.slice.cpu.scopes_kept, 2);
    assert_eq!(manifest.slice.cpu.scopes_dropped, 1);
    assert_eq!(manifest.slice.not_preserved, slice.report.not_preserved);
    assert!(!manifest.slice.not_preserved.is_empty());
}

#[cfg(feature = "utrace")]
#[test]
fn bundle_cli_writes_three_consistent_files() {
    let input = temp_fixture_path("utrace");
    let directory = temp_fixture_path("bundle");
    std::fs::write(&input, fixture_bytes(COMPARISON_WORK_TRACE)).unwrap();
    let result = binary()
        .args([
            "utrace",
            "bundle",
            input.to_str().unwrap(),
            "-o",
            directory.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    let read = |name: &str| std::fs::read(directory.join(name));
    let (manifest_bytes, digest_bytes, slice_bytes) = (
        read("bundle.json"),
        read("digest.json"),
        read("slice.utrace"),
    );
    let text = binary()
        .args([
            "utrace",
            "bundle",
            input.to_str().unwrap(),
            "--output",
            directory.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_dir_all(&directory);
    assert_eq!(
        result.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stderr.is_empty());
    let stdout: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(stdout["status"], "ok");

    let manifest: Value = serde_json::from_slice(&manifest_bytes.unwrap()).unwrap();
    assert_eq!(stdout["manifest"], manifest);
    assert_eq!(manifest["schema"], "utrace-run-bundle");
    assert_eq!(manifest["schema_version"], 1);
    assert_eq!(manifest["tool"]["version"], env!("CARGO_PKG_VERSION"));
    let digest_bytes = digest_bytes.unwrap();
    let slice_bytes = slice_bytes.unwrap();
    let fingerprint = |bytes: &[u8]| {
        format!(
            "fnv1a64:{:016x}",
            utrace::SourceIdentity::from_bytes(bytes).fingerprint
        )
    };
    assert_eq!(manifest["files"]["digest"]["path"], "digest.json");
    assert_eq!(manifest["files"]["digest"]["bytes"], digest_bytes.len());
    assert_eq!(
        manifest["files"]["digest"]["fingerprint"],
        fingerprint(&digest_bytes)
    );
    assert_eq!(manifest["files"]["slice"]["path"], "slice.utrace");
    assert_eq!(manifest["files"]["slice"]["bytes"], slice_bytes.len());
    assert_eq!(
        manifest["files"]["slice"]["fingerprint"],
        fingerprint(&slice_bytes)
    );
    assert_eq!(manifest["windows"][0]["window"], "100:200100");
    assert_eq!(manifest["windows"][0]["reasons"][1]["kind"], "worst_frame");

    let digest: Value = serde_json::from_slice(&digest_bytes).unwrap();
    assert_eq!(digest["schema"], "utrace-digest");
    assert_eq!(
        digest["capture"]["source_fingerprint"],
        manifest["source"]["fingerprint"]
    );
    // The slice is a valid trace that keeps the window's scopes.
    let sliced = utrace::dashboard(&slice_bytes).expect("slice opens");
    assert_eq!(sliced.cpu.batches.intervals, 2);

    assert_eq!(text.status.code(), Some(0));
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("windows: 1 (200.000 ms kept)"), "{text}");
    assert!(text.contains("worst frame (100.00 ms)"), "{text}");
}

#[cfg(feature = "utrace")]
#[test]
fn bundle_cli_writes_the_index_and_names_it() {
    let input = temp_fixture_path("utrace");
    let directory = temp_fixture_path("bundle-index");
    std::fs::write(&input, fixture_bytes(COMPARISON_WORK_TRACE)).unwrap();
    let result = binary()
        .args([
            "utrace",
            "bundle",
            input.to_str().unwrap(),
            "-o",
            directory.to_str().unwrap(),
            "--index",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    let manifest = std::fs::read(directory.join("bundle.json"));
    let index = std::fs::read(directory.join("index.utidx"));
    let index_info = binary()
        .args([
            "utrace",
            "index",
            "info",
            directory.join("index.utidx").to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    let stdin = binary()
        .args([
            "utrace",
            "bundle",
            "-",
            "-o",
            directory.to_str().unwrap(),
            "--index",
        ])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_dir_all(&directory);
    assert_eq!(
        result.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let manifest: Value = serde_json::from_slice(&manifest.unwrap()).unwrap();
    let index = index.unwrap();
    assert_eq!(manifest["files"]["index"]["path"], "index.utidx");
    assert_eq!(manifest["files"]["index"]["bytes"], index.len());
    assert_eq!(
        manifest["files"]["index"]["format_version"],
        utrace_parser::utrace_index::FORMAT_VERSION
    );
    // The index describes the same capture the bundle names.
    let info: Value = serde_json::from_slice(&index_info.stdout).unwrap();
    assert_eq!(
        format!(
            "fnv1a64:{:016x}",
            info["result"]["source"]["fingerprint"].as_u64().unwrap()
        ),
        manifest["source"]["fingerprint"]
    );
    assert_eq!(stdin.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&stdin.stderr).contains("--index needs a capture file"));
}

#[cfg(feature = "utrace")]
#[test]
fn index_cli_builds_windowed_indexes_and_reports_missing_scope_tables() {
    let input = temp_fixture_path("utrace");
    let output = temp_fixture_path("utidx");
    std::fs::write(&input, fixture_bytes(COMPARISON_WORK_TRACE)).unwrap();
    let trace = input.to_str().unwrap();
    let index = output.to_str().unwrap();
    let run = |arguments: &[&str]| {
        binary()
            .args(["utrace", "index"])
            .args(arguments)
            .output()
            .unwrap()
    };
    for (flags, expected) in [
        (vec!["--auto-windows", "--no-digest"], "requires a digest"),
        (
            vec!["--window", "1:2", "--auto-windows"],
            "cannot be combined",
        ),
        (vec!["--window", "5:4"], "start must precede its end"),
    ] {
        let mut args = vec!["build", trace, "-o", index];
        args.extend(flags);
        let result = run(&args);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains(expected));
        assert!(!output.exists());
    }
    let result = run(&[
        "build",
        trace,
        "-o",
        index,
        "--window",
        "50:60",
        "--window=1:10",
        "--window",
        "10:20",
        "--no-scopes",
    ]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let json = run(&["info", index, "--format", "json"]);
    assert!(json.status.success());
    let info: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(
        info["result"]["kept_windows"],
        serde_json::json!([
            {"start_cycle": 1, "end_cycle": 20},
            {"start_cycle": 50, "end_cycle": 60}
        ])
    );
    let text = run(&["info", index]);
    assert!(text.status.success());
    assert!(String::from_utf8_lossy(&text.stdout).contains("[1..20)"));
    for command in ["instances", "callers"] {
        let result = run(&[command, index, "--spec-id", "1", "--format", "json"]);
        assert!(!result.status.success());
        let error: Value = serde_json::from_slice(&result.stderr).unwrap();
        assert_eq!(error["kind"], "not_found");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("index was built without scope tables (--no-scopes)")
        );
    }
    let result = run(&["intervals", index, "--window", "1:20"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    std::fs::remove_file(&output).unwrap();
    let result = run(&["build", trace, "-o", index, "--auto-windows"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let auto = run(&["info", index, "--format", "json"]);
    let info: Value = serde_json::from_slice(&auto.stdout).unwrap();
    assert!(
        !info["result"]["kept_windows"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    std::fs::remove_file(&input).unwrap();
    std::fs::remove_file(&output).unwrap();
}

#[cfg(feature = "utrace")]
#[test]
fn bundle_cli_reports_usage_range_and_io_errors() {
    let input = temp_fixture_path("utrace");
    std::fs::write(&input, fixture_bytes(COMPARISON_WORK_TRACE)).unwrap();
    let blocker = temp_fixture_path("not-a-directory");
    std::fs::write(&blocker, b"file").unwrap();
    let run = |arguments: &[&str]| binary().args(arguments).output().unwrap();
    let path = input.to_str().unwrap();
    let missing_output = run(&["utrace", "bundle", path]);
    let unknown = run(&["utrace", "bundle", path, "-o", "x", "--window", "1:2"]);
    let range = run(&[
        "utrace",
        "bundle",
        path,
        "-o",
        "unused-bundle-dir",
        "--from-bookmark",
        "Measuring",
        "--format",
        "json",
    ]);
    let io = run(&[
        "utrace",
        "bundle",
        path,
        "-o",
        blocker.join("bundle").to_str().unwrap(),
        "--format",
        "json",
    ]);
    let help = run(&["utrace", "bundle", "--help"]);
    let _ = std::fs::remove_file(&input);
    let _ = std::fs::remove_file(&blocker);

    assert_eq!(missing_output.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&missing_output.stderr).contains("--output"));
    assert_eq!(unknown.status.code(), Some(64));
    assert_eq!(range.status.code(), Some(64));
    let error: Value = serde_json::from_slice(&range.stderr).unwrap();
    assert_eq!(error["kind"], "range");
    assert!(!std::path::Path::new("unused-bundle-dir").exists());
    assert_eq!(io.status.code(), Some(4));
    let error: Value = serde_json::from_slice(&io.stderr).unwrap();
    assert_eq!(error["kind"], "io");
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("bundle.json"));
}

/// The web e2e tests open a bundle generated from the committed tiny trace.
/// Regenerate it with `UTRACE_UPDATE_WEB_BUNDLE=1 cargo test --test tiny_corpus`.
#[cfg(feature = "utrace")]
#[test]
fn committed_web_bundle_fixture_matches_the_bundle_command() {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/e2e/fixtures/tiny-bundle");
    let bundle = tiny_bundle();
    let mut manifest = serde_json::to_value(&bundle.manifest).unwrap();
    let slice_hex = bundle
        .slice
        .chunks(32)
        .map(|line| {
            line.iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
                + "\n"
        })
        .collect::<String>();
    if std::env::var_os("UTRACE_UPDATE_WEB_BUNDLE").is_some() {
        std::fs::create_dir_all(&directory).unwrap();
        let mut pretty = serde_json::to_vec_pretty(&manifest).unwrap();
        pretty.push(b'\n');
        std::fs::write(directory.join("bundle.json"), pretty).unwrap();
        std::fs::write(directory.join("digest.json"), &bundle.digest_json).unwrap();
        std::fs::write(
            directory.join("slice.utrace.hex"),
            format!(
                "# Slice of tests/fixtures/tiny/comparison-work.utrace.hex written by\n# `uasset utrace bundle`; see tests/tiny_corpus.rs to regenerate.\n{slice_hex}"
            ),
        )
        .unwrap();
    }
    let read = |name: &str| {
        std::fs::read(directory.join(name)).unwrap_or_else(|error| {
            panic!("{name}: {error}; regenerate with UTRACE_UPDATE_WEB_BUNDLE=1")
        })
    };
    let mut committed: Value = serde_json::from_slice(&read("bundle.json")).unwrap();
    // The tool version changes with every release and does not affect the e2e tests.
    committed["tool"]["version"] = Value::Null;
    manifest["tool"]["version"] = Value::Null;
    assert_eq!(
        committed, manifest,
        "bundle.json is stale; regenerate with UTRACE_UPDATE_WEB_BUNDLE=1"
    );
    assert_eq!(
        read("digest.json"),
        bundle.digest_json,
        "digest.json is stale; regenerate with UTRACE_UPDATE_WEB_BUNDLE=1"
    );
    assert_eq!(
        fixture_bytes(&String::from_utf8(read("slice.utrace.hex")).unwrap()),
        bundle.slice,
        "slice.utrace.hex is stale; regenerate with UTRACE_UPDATE_WEB_BUNDLE=1"
    );
}
