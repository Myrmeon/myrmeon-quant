//! myrmeon-replay: deterministic Backtest runner using the shared Rust kernel.
//!
//! # Exit convention (I08)
//!
//! Completion is judged from the real `outcome.status` of the produced report, never
//! from determinism alone:
//!
//! | exit | meaning |
//! |------|---------|
//! | `0`  | `outcome.status == "COMPLETE"` — a complete, data-quality-accepted run. This is the ONLY success code. |
//! | `1`  | runtime/config failure with no usable report (no completion claim). |
//! | `2`  | usage error (unchanged). |
//! | `3`  | `outcome.status == "ABORTED"` (early termination, resource cap or non-determinism). The partial report is still printed on stdout and written to `--out`; it preserves the real computed input/time ranges and must never be presented as a complete result. |
//! | `4`  | data-quality refusal (`DATA_QUALITY_NOT_ACCEPTED`, fail closed): no performance result exists. A structured refusal record is written to `--out` stating `outcome.status = "REFUSED"` / `reason = "DATA_QUALITY_REFUSED"` and `complete = false`. |
//!
//! A caller must never derive "deploy/complete success" from exit `0` alone or from the
//! legacy `deterministic` field: it must read `outcome.status`. The MCP facade, the
//! durable task ledger and the batch runners in this candidate implement exactly that.
//!
//! The `--out` report for `ABORTED` is the real partial result: the shared kernel already
//! records `outcome.detail.aborted_runs`, `input` accounting and the real
//! `logical_time.first/last_available_at_ns` window of the data that was actually
//! consumed, so a consumer can retain the partial range instead of inventing success.

use myrmeon_core::error::EconError;
use myrmeon_core::json::Json;
use myrmeon_core::sha256;
use myrmeon_runtime::backtest;
use myrmeon_runtime::jsonutil;
use std::path::{Path, PathBuf};

/// Exit code: a real complete run (`outcome.status == COMPLETE`).
const EXIT_COMPLETE: i32 = 0;
/// Exit code: runtime/config failure (no report / cannot judge completion).
const EXIT_FAILED: i32 = 1;
/// Exit code: usage error.
const EXIT_USAGE: i32 = 2;
/// Exit code: aborted run with a preserved partial report.
const EXIT_ABORTED: i32 = 3;
/// Exit code: data-quality refusal (fail closed, no performance result).
const EXIT_DATA_QUALITY_REFUSED: i32 = 4;

const OUTCOME_COMPLETE: &str = "COMPLETE";
const OUTCOME_ABORTED: &str = "ABORTED";
const OUTCOME_REFUSED: &str = "REFUSED";
const DATA_QUALITY_PREFIX: &str = "DATA_QUALITY_NOT_ACCEPTED";

fn main() {
    if myrmeon_runtime::cli::print_info(env!("CARGO_BIN_NAME"), "--config FILE [--out FILE] | --check-config FILE | --research") {
        return;
    }
    let explicit: Vec<_> = std::env::args_os().skip(1).collect();
    if let [action, path] = explicit.as_slice() {
        if action == "--check-config" {
            let path = Path::new(path);
            let result = match backtest::BacktestConfig::load(path) {
                Ok(_) => config_identity(path).set("ok", Json::Bool(true)),
                Err(err) => Json::object().set("ok", Json::Bool(false))
                    .set("error", Json::str("INVALID_BACKTEST_CONFIG"))
                    .set("detail", Json::str(err.to_string())),
            };
            let ok = result.get("ok").and_then(Json::as_bool) == Some(true);
            println!("{}", result.canonical_string());
            std::process::exit(if ok { EXIT_COMPLETE } else { EXIT_FAILED });
        }
    }
    if std::env::args().nth(1).as_deref()==Some("--research") {
        match myrmeon_runtime::research::run(){Ok(v)=>println!("{}",v.canonical_string()),Err(e)=>{eprintln!("{e}");std::process::exit(1);}}
        return;
    }

    let mut args = std::env::args().skip(1);
    let mut config: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => config = args.next().map(PathBuf::from),
            "--out" => output = args.next().map(PathBuf::from),
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(EXIT_USAGE);
            }
        }
    }
    let Some(config) = config else {
        eprintln!("usage: myrmeon-replay --config <backtest.json> [--out report.json]");
        std::process::exit(EXIT_USAGE);
    };
    let config_identity = config_identity(&config);
    let result = {
        let mut stdout = std::io::BufWriter::with_capacity(64 * 1024, std::io::stdout().lock());
        backtest::run_report(&config, output.as_deref(), &mut stdout)
    };
    match result {
        Ok(outcome) => {
            let status = outcome
                .get("status")
                .and_then(Json::as_str)
                .unwrap_or("")
                .to_string();
            let reason = outcome
                .get("reason")
                .and_then(Json::as_str)
                .unwrap_or("UNKNOWN")
                .to_string();
            match status.as_str() {
                OUTCOME_COMPLETE => {
                    // Only a real COMPLETE outcome returns success.
                    std::process::exit(EXIT_COMPLETE);
                }
                OUTCOME_ABORTED => {
                    eprintln!(
                        "outcome ABORTED ({reason}): the partial result is preserved and was \
                         written to --out; this is not a complete backtest result"
                    );
                    std::process::exit(EXIT_ABORTED);
                }
                OUTCOME_REFUSED => {
                    eprintln!(
                        "outcome REFUSED ({reason}): no complete performance result exists; \
                         refusing to report success"
                    );
                    std::process::exit(EXIT_DATA_QUALITY_REFUSED);
                }
                other => {
                    eprintln!(
                        "unrecognized outcome.status {other:?}: completion cannot be proven; \
                         refusing to report success"
                    );
                    std::process::exit(EXIT_FAILED);
                }
            }
        }
        Err(err) => {
            let rendered = err.to_string();
            if is_data_quality_refusal(&err) {
                // Fail closed: the input did not satisfy the declared data-quality policy.
                // Write a structured refusal record so callers can distinguish this from a
                // crash and never treat it as a complete result.
                let refusal = refusal_record(&config, &config_identity, &rendered, output.as_deref());
                if let Some(path) = output.as_deref() {
                    if let Err(save_err) = jsonutil::save(path, &refusal) {
                        eprintln!("could not write refusal record to {}: {save_err}", path.display());
                    }
                }
                println!("{}", refusal.canonical_string());
                eprintln!(
                    "data-quality refusal ({DATA_QUALITY_PREFIX}): no complete performance \
                     result exists; refusing to report success"
                );
                std::process::exit(EXIT_DATA_QUALITY_REFUSED);
            }
            eprintln!("backtest failed: {rendered}");
            std::process::exit(EXIT_FAILED);
        }
    }
}

/// True only for the kernel's fail-closed data-quality refusal (not a generic failure).
fn is_data_quality_refusal(error: &EconError) -> bool {
    matches!(error, EconError::InvalidInput(message) if message.contains(DATA_QUALITY_PREFIX))
}

fn config_identity(path: &Path) -> Json {    let digest = match std::fs::read(path) {
        Ok(bytes) => sha256::hex(&sha256::sha256(&bytes)),
        Err(err) => format!("UNREADABLE:{err}"),
    };
    Json::object()
        .set("config", Json::str(path.to_string_lossy().to_string()))
        .set("config_sha256", Json::str(digest))
}

/// Structured, fail-closed refusal document (`myrmeon-backtest-refusal/1`).
///
/// It deliberately carries no performance fields: the run was refused before any
/// economic result existed, so nothing may be presented as complete.
fn refusal_record(
    config: &Path,
    config_identity: &Json,
    rendered_error: &str,
    output: Option<&Path>,
) -> Json {
    Json::object()
        .set("schema", Json::str("myrmeon-backtest-refusal/1"))
        .set("generated_ns", Json::int(jsonutil::now_ns()))
        .set(
            "outcome",
            Json::object()
                .set("status", Json::str(OUTCOME_REFUSED))
                .set("reason", Json::str("DATA_QUALITY_REFUSED"))
                .set("aborted", Json::Bool(false))
                .set("complete", Json::Bool(false))
                .set(
                    "detail",
                    Json::object()
                        .set("error", Json::str(rendered_error.to_string()))
                        .set("data_quality_accepted", Json::Bool(false)),
                ),
        )
        .set("input", config_identity.clone())
        .set("config", Json::str(config.to_string_lossy().to_string()))
        .set(
            "output",
            match output {
                Some(path) => Json::str(path.to_string_lossy().to_string()),
                None => Json::Null,
            },
        )
        .set(
            "data_quality",
            Json::object()
                .set("accepted", Json::Bool(false))
                .set(
                    "detail",
                    Json::str(
                        "the configured data-quality policy refused the recorded input; no \
                         performance result was computed or may be presented",
                    ),
                ),
        )
        .set("complete", Json::Bool(false))
        .set(
            "result_may_be_presented_as_complete",
            Json::Bool(false),
        )
        .set("exit_code", Json::int(EXIT_DATA_QUALITY_REFUSED as i64))
}
