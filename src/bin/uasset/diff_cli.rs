//! `uasset utrace diff <baseline-digest> <candidate-digest>`.

use std::ffi::OsString;
use std::path::PathBuf;

use super::{OutputFormat, parse_format};

#[derive(Debug, Eq, PartialEq)]
pub(super) enum DiffCommand {
    Run(DiffCliOptions),
    Help,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct DiffCliOptions {
    baseline: PathBuf,
    candidate: PathBuf,
    format: OutputFormat,
}

pub(super) const UTRACE_DIFF_HELP: &str = "\
Usage: uasset utrace diff <baseline-digest.json> <candidate-digest.json> [--format text|json]

Compare two `uasset utrace digest --format json` files, typically yesterday's
run and today's. Reports whether frame time moved materially (p99 thresholds of
0.5 ms and 5%: a materiality rule, not a significance test) and the scopes that
explain the mean frame-time change, matched by thread name plus scope name,
with an explicit remainder.

Whole analysis ranges are compared: regimes are detected per run and do not
line up across runs. Both digests must have the current schema version and the
same range rule (for example both --from-bookmark Measuring --to-bookmark
Results). Digest both runs with --rows complete for the most complete matching;
scopes absent from a top-N table are reported as not comparable.

Options:
  --format text|json      Output format (default text).
";

pub(super) fn parse_utrace_diff(arguments: Vec<OsString>) -> Result<DiffCommand, String> {
    let mut format = OutputFormat::Text;
    let mut inputs = Vec::new();
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let text = argument
            .to_str()
            .ok_or_else(|| "diff arguments must be valid UTF-8".to_owned())?;
        match text.split_once('=') {
            Some(("--format", value)) => format = parse_format(value.as_ref())?,
            _ => match text {
                "-h" | "--help" => return Ok(DiffCommand::Help),
                "--format" => {
                    format = parse_format(
                        &arguments
                            .next()
                            .ok_or_else(|| "--format requires text or json".to_owned())?,
                    )?;
                }
                _ if text.starts_with('-') => {
                    return Err(format!("unknown diff option {text:?}"));
                }
                _ => inputs.push(PathBuf::from(text)),
            },
        }
    }
    let [baseline, candidate]: [PathBuf; 2] = inputs
        .try_into()
        .map_err(|_| "diff requires exactly two digest files: <baseline> <candidate>".to_owned())?;
    Ok(DiffCommand::Run(DiffCliOptions {
        baseline,
        candidate,
        format,
    }))
}

#[cfg(feature = "utrace")]
pub(super) fn diff_utrace(options: &DiffCliOptions) -> u8 {
    use super::{
        EXIT_INTERNAL, EXIT_IO, EXIT_MALFORMED, EXIT_UNSUPPORTED, UtraceErrorOutput, write_stdout,
        write_utrace_error,
    };
    use utrace_parser::utrace_digest::{DiffError, diff_digests, render_diff_text};

    let mut sources = Vec::with_capacity(2);
    for path in [&options.baseline, &options.candidate] {
        match std::fs::read(path) {
            Ok(bytes) => sources.push(bytes),
            Err(error) => {
                write_utrace_error(
                    options.format,
                    UtraceErrorOutput::io(path.display().to_string(), error.to_string()),
                );
                return EXIT_IO;
            }
        }
    }
    let diff = match diff_digests(&sources[0], &sources[1]) {
        Ok(diff) => diff,
        Err(error) => {
            let (kind, exit_code) = match error {
                DiffError::Parse { .. } => ("malformed_data", EXIT_MALFORMED),
                _ => ("incompatible", EXIT_UNSUPPORTED),
            };
            let path = match &error {
                DiffError::Parse { side, .. }
                | DiffError::NotADigest { side, .. }
                | DiffError::Version { side, .. }
                    if *side == utrace_parser::utrace_digest::Side::Candidate =>
                {
                    &options.candidate
                }
                _ => &options.baseline,
            };
            write_utrace_error(
                options.format,
                UtraceErrorOutput {
                    kind,
                    ..UtraceErrorOutput::io(path.display().to_string(), error.to_string())
                },
            );
            return exit_code;
        }
    };
    let rendered = match options.format {
        OutputFormat::Text => Ok(render_diff_text(&diff).into_bytes()),
        OutputFormat::Json => serde_json::to_vec(&diff).map(|mut rendered| {
            rendered.push(b'\n');
            rendered
        }),
    };
    match rendered {
        Ok(rendered) => write_stdout(&rendered),
        Err(error) => {
            eprintln!("uasset: failed to serialize utrace diff: {error}");
            EXIT_INTERNAL
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<DiffCommand, String> {
        parse_utrace_diff(arguments.iter().copied().map(OsString::from).collect())
    }

    #[test]
    fn parses_two_inputs_and_a_format() {
        assert_eq!(
            parse(&["a.json", "--format=json", "b.json"]).unwrap(),
            DiffCommand::Run(DiffCliOptions {
                baseline: PathBuf::from("a.json"),
                candidate: PathBuf::from("b.json"),
                format: OutputFormat::Json,
            })
        );
        assert_eq!(parse(&["--help"]).unwrap(), DiffCommand::Help);
        assert!(parse(&["a.json"]).unwrap_err().contains("exactly two"));
        assert!(parse(&["a", "b", "c"]).unwrap_err().contains("exactly two"));
        assert!(
            parse(&["a", "b", "--rows"])
                .unwrap_err()
                .contains("unknown")
        );
        assert!(parse(&["a", "b", "--format"]).is_err());
    }
}
