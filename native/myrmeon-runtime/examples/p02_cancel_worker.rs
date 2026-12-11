//! Qualification worker for a pending native IOC. Connects only to the local Service.
//! The strategy receives an installed order ID in its ordinary decision receipt and
//! proposes a cancel with the validity ticket of a later, independently issued cut.
use myrmeon_core::core::proposal_for;
use myrmeon_core::event::{Action, Disposition, MarketCut};
use myrmeon_core::fixed::Qty;
use myrmeon_core::ids::{
    ChannelId, DecisionKey, DecisionSlot, Digest, LogicalOrderId, LogicalRunId, ScopeId, Side,
    StrategyId, TriggerKey,
};
use myrmeon_core::json::Json;
use myrmeon_platform::clock::boot_namespace;
use myrmeon_platform::ipc::{handshake_client, read_frame, set_timeouts, write_frame, PeerRole};
use myrmeon_runtime::{jsonutil, protocol, worker::WorkerConfig};
use std::error::Error;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args().nth(2).ok_or("expected --config PATH")?;
    let config = WorkerConfig::load(Path::new(&path))?;
    let address: SocketAddr = config.service_addr.parse()?;
    if !address.ip().is_loopback() {
        return Err("fixture requires loopback".into());
    }
    let mut socket = TcpStream::connect(address)?;
    set_timeouts(&socket, 12_000, 12_000)?;
    handshake_client(
        &mut socket,
        PeerRole::Worker,
        &config.token,
        &boot_namespace(&config.boot_file)?,
        &config.strategy_id,
    )?;
    let install = protocol::message(protocol::WORKER_INSTALL)
        .set("strategy", Json::str(&config.strategy_id))
        .set("execution_instrument", Json::str(&config.instrument))
        .set("source_bindings", Json::array(Vec::new()))
        .set("manifest", config.manifest.to_json())
        .set("program", config.program.to_json())
        .set("mode", Json::str(config.mode.as_str()))
        .set("logical_run", Json::str(&config.logical_run))
        .set("engine", Json::str("legacy"));
    write_frame(&mut socket, &install)?;
    let installed = read_frame(&mut socket)?;
    protocol::expect_kind(&installed, protocol::WORKER_INSTALLED)?;
    let generation = installed.int_field("auth_generation")? as u64;
    jsonutil::save(
        &config.ready_file,
        &Json::object().set("status", Json::str("READY")),
    )?;
    let strategy = StrategyId::new(&config.strategy_id)?;
    let run = LogicalRunId::new(&config.logical_run)?;
    let mut target: Option<LogicalOrderId> = None;
    let mut awaiting = false;
    let mut count = 0;
    let mut cancellation = None;
    let mut accepted_cancel = false;
    loop {
        let frame = read_frame(&mut socket)?;
        match frame.str_field("type")? {
            protocol::MARKET_CUT if !awaiting => {
                count += 1;
                // Allow the normal writer to notify the OMS that the IOC entered the venue.
                if target.is_some() && count < 3 {
                    continue;
                }
                let cut = MarketCut::from_json(frame.get("cut").ok_or("missing cut")?)?;
                let revision = frame
                    .get("account")
                    .ok_or("missing account")?
                    .int_field("economic_revision")? as u64;
                let action = if let Some(id) = target {
                    Action::Cancel {
                        venue: cut.venue.clone(),
                        instrument: cut.instrument.clone(),
                        target: id,
                    }
                } else {
                    Action::PlaceIoc {
                        venue: cut.venue.clone(),
                        instrument: cut.instrument.clone(),
                        product: config.product,
                        side: Side::Buy,
                        price: cut.asks.first().ok_or("missing ask")?.price,
                        qty: Qty::parse("2")?,
                    }
                };
                let trigger = TriggerKey {
                    mode: config.mode,
                    logical_run: run.clone(),
                    scope: ScopeId::new(format!("{}-{}", cut.venue, cut.instrument))?,
                    schedule_digest: Digest::of(b"p02-controlled-cancellation"),
                    channel: ChannelId::new("book")?,
                    canonical_occurrence_key: cut.cut_ref.digest().hex(),
                };
                let key = DecisionKey {
                    strategy_id: strategy.clone(),
                    strategy_version: config.manifest.strategy_version.clone(),
                    trigger_digest: trigger.digest(),
                    predecessor_revision: revision,
                    decision_slot: DecisionSlot(1),
                };
                let mut proposal = proposal_for(
                    key,
                    trigger,
                    cut.cut_ref.clone(),
                    strategy.clone(),
                    run.clone(),
                    generation,
                    revision,
                    vec![action],
                );
                if target.is_none() {
                    proposal
                        .dependencies
                        .push(protocol::execution_price_ref(&cut, config.product));
                }
                let request = protocol::proposal_message(&proposal).set(
                    "order_validity",
                    frame
                        .get("order_validity")
                        .ok_or("missing validity")?
                        .clone(),
                );
                write_frame(&mut socket, &request)?;
                if target.is_some() {
                    cancellation = Some(request);
                }
                awaiting = true;
            }
            protocol::DECISION_RECEIPT => {
                let receipt = protocol::receipt_from(&frame)?;
                println!("{}", receipt.to_json().canonical_string());
                if accepted_cancel && matches!(receipt.disposition, Disposition::Duplicate) {
                    return Ok(());
                }
                if !matches!(receipt.disposition, Disposition::Accepted) {
                    return Err(format!("unexpected disposition {:?}", receipt.disposition).into());
                }
                if target.is_none() {
                    target = Some(
                        receipt
                            .order_refs
                            .first()
                            .ok_or("placement lacks order")?
                            .logical_order_id,
                    );
                    awaiting = false;
                } else {
                    accepted_cancel = true;
                    write_frame(&mut socket, cancellation.as_ref().ok_or("missing cancel")?)?;
                }
            }
            protocol::ERROR => {
                return Err(format!("service error {}", frame.canonical_string()).into())
            }
            _ => {}
        }
    }
}
