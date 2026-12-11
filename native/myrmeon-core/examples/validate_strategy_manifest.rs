//! `validate_strategy_manifest` - deterministic manifest-v2 / component-plan / source
//! binding validation through the REAL Rust install path (supplement MC/1, MC-02).
//!
//! The management MCP facade treats this example as the single authoritative validator:
//! it performs exactly the checks a strategy install performs, plus the identity
//! cross-checks that bind the manifest to the supplied plan and bindings:
//!
//! * strict `myrmeon-strategy-manifest/2` parse (unknown fields rejected),
//! * `StrategyManifest::verify()` (schema/engine/operator-set/state/limits/capabilities),
//! * `CalculationPlan::from_json` + compiled-plan shape (unknown component/version,
//!   duplicate instance, cycle, node/state/work bounds),
//! * per-instance `validate_component_plan` against the STATIC builtin registry:
//!   declared source bindings only, port/unit/channel membership, raw-field channel
//!   compatibility, depth requirements, required ports, per-event work budget,
//!   decision-trigger declaration, rule-operand declaration and execution authority,
//! * `Program::from_json` + `Program::verify(&manifest)`,
//! * identity cross-checks: `artifact_digest == plan.digest()`,
//!   `manifest.calculation_plan == supplied plan`,
//!   `manifest.source_bindings == supplied bindings`, warmup/dependency declarations,
//!   execution scope product compatibility.
//!
//! No floats, no clock, no randomness: the same input always produces byte-identical
//! canonical JSON output (the example itself re-runs the whole validation and compares).
//!
//! Usage: `validate_strategy_manifest --input <request.json>`
//!        `validate_strategy_manifest` (request JSON on stdin)
//!
//! Request document (`myrmeon-manifest-validation-request/1`, strict top-level fields):
//! {
//!   "schema": "myrmeon-manifest-validation-request/1",        // optional
//!   "manifest": { ...myrmeon-strategy-manifest/2... },        // required
//!   "component_plan": { ...myrmeon-calculation-plan/1... },   // optional (else manifest's)
//!   "source_bindings": [ ...myrmeon-source-binding/1... ],    // optional (else manifest's)
//!   "program": { ...myrmeon-strategy-ir/1... },               // optional (else empty)
//!   "execution_scope": {"venue": "...", "instrument": "...", "product": "SPOT|PERP"}
//! }
//!
//! Exit codes: 0 = valid, 1 = validation failed, 2 = usage / unreadable input.

use std::io::Read;
use myrmeon_core::json::Json;
use myrmeon_core::manifest_validation::validate;
const VALIDATION_SCHEMA: &str = "myrmeon-mcp-validation/1";
fn invalid_document_output(code: &str, message: &str) -> Json {
    Json::object()
        .set("schema", Json::str(VALIDATION_SCHEMA))
        .set("ok", Json::Bool(false))
        .set("deterministic", Json::Bool(false))
        .set("validation_digest", Json::Null)
        .set(
            "errors",
            Json::array(vec![Json::object()
                .set("stage", Json::str("document"))
                .set("code", Json::str(code))
                .set("message", Json::str(message))]),
        )
}

fn read_request() -> Result<Json, String> {
    let mut input_path: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--input" => input_path = args.next(),
            "--help" => {
                eprintln!(
                    "usage: validate_strategy_manifest [--input <request.json>]  \
                     (stdin otherwise)"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    let text = match input_path {
        Some(path) => std::fs::read_to_string(&path)
            .map_err(|error| format!("cannot read input {path}: {error}"))?,
        None => {
            let mut buffer = String::new();
            std::io::stdin()
                .take(9 * 1024 * 1024)
                .read_to_string(&mut buffer)
                .map_err(|error| format!("cannot read stdin: {error}"))?;
            buffer
        }
    };
    if text.len() > 8 * 1024 * 1024 {
        return Err("request document exceeds the 8 MiB canonical JSON bound".into());
    }
    Json::parse(&text).map_err(|error| format!("request is not canonical JSON: {error}"))
}

fn main() {
    let doc = match read_request() {
        Ok(doc) => doc,
        Err(error) => {
            println!(
                "{}",
                invalid_document_output("INVALID_REQUEST", &error).canonical_string()
            );
            eprintln!("validate_strategy_manifest: {error}");
            std::process::exit(2);
        }
    };
    if doc.as_object().is_none() {
        println!(
            "{}",
            invalid_document_output("INVALID_DOCUMENT", "request must be a JSON object")
                .canonical_string()
        );
        std::process::exit(1);
    }
    let output = validate(&doc);
    println!("{}", output.canonical_string());
    if output.bool_field("ok").unwrap_or(false) {
        std::process::exit(0);
    } else {
        std::process::exit(1);
    }
}
