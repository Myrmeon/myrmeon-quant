//! Process witness. Set MYRMEON_PROCESS_FIXTURE_CONFIGS to the approved PAPER fixture directory.
use myrmeon_core::json::Json;
use myrmeon_core::strategy::{builtins,ExecutionAuthorization,StrategyManifest};
use myrmeon_runtime::worker::WorkerConfig;
use std::path::PathBuf;
#[test]
fn two_authorized_windows_same_market_release() {
    let Some(directory)=std::env::var_os("MYRMEON_PROCESS_FIXTURE_CONFIGS").map(PathBuf::from) else {return;};
    let worker=WorkerConfig::load(&directory.join("worker.json")).unwrap();
    let path=std::env::temp_dir().join(format!("myrmeon-b1-fixtures-{}.json",std::process::id()));
    let registry=builtins::registry().unwrap();
    let rows=[("short",100_000_000i64),("long",301_000_000_000)].into_iter().map(|(tag,window)| {
        let mut manifest=StrategyManifest::component_plan_manifest(tag,"1.0.0",worker.component_plan.clone().unwrap(),
            worker.source_bindings.clone(),worker.decision_triggers.clone(),worker.product,worker.authorized_capabilities.clone(),&registry).unwrap();
        manifest.order_deadline_ns=Some(window);
        manifest.verify().unwrap();
        let grant=ExecutionAuthorization::new(format!("operator-{tag}"),manifest.strategy_id.clone(),"1.0.0",manifest.digest(),window,1).unwrap();
        Json::object().set("manifest",manifest.to_json()).set("grant",grant.to_json())
    }).collect();
    std::fs::write(&path,Json::array(rows).canonical_bytes()).unwrap();
    let root=PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap().to_path_buf();
    let status=std::process::Command::new("python").arg(root.join("tools/verify_service_deadlines.py")).arg("--fixtures").arg(&path)
        .arg("--configs").arg(directory).arg("--bins").arg(PathBuf::from(env!("CARGO_BIN_EXE_myrmeon-trading-service")).parent().unwrap())
        .arg("--output").arg(root.join("native/target/b1-service")).status().unwrap();
    std::fs::remove_file(path).unwrap();
    assert!(status.success());
}

