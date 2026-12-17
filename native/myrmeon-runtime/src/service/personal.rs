use super::*;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Queue {
    pending: VecDeque<String>,
    reasons: BTreeMap<String, String>,
    restored: bool,
    maintenance: Option<(u64, Json)>,
    registration_seq: BTreeMap<InstrumentId, u64>,
}

fn denied() -> EconError {
    EconError::Unsupported("PERSONAL_REQUEST_INVALID")
}

fn status(rt: &Runtime, id: &str) -> Result<Json> {
    let seq = rt.core().personal_sequence(id).ok_or_else(denied)?;
    if seq > rt.journal.durable_prefix() {
        return Ok(Json::object()
            .set("status", Json::str("OK"))
            .set("request_id", Json::str(id))
            .set("phase", Json::str("REQUEST"))
            .set("state", Json::str("AWAITING_JOURNAL")));
    }
    let mut row = personal_gateway::status(rt, id)?;
    if row.str_field("request") == Ok("WAITING") {
        if let Some(reason) = rt.personal.reasons.get(id) {
            row = row.set("reason", Json::str(reason));
        }
    }
    Ok(row)
}

fn restore(rt: &mut Runtime) -> Result<()> {
    if !rt.personal.restored {
        let mono = rt.authority.now();
        let logical = rt.visible_time(&mono, None);
        for id in rt.core().personal_waiting() {
            rt.core_mut().reject_personal_request(
                &id,
                "RESTART_REVIEW_REQUIRED",
                &logical,
                &mono,
            )?;
            flush_core_events(rt);
        }
        rt.personal.restored = true;
    }
    Ok(())
}

// Only an explicit operator request can reopen a personal-only owner. No old intent is dispatched.
fn resume(rt: &mut Runtime, req: &Json, id: &str) -> Result<Json> {
    let reply = |state: &str| Ok(Json::object().set("status",Json::str("OK"))
        .set("request_id",Json::str(id)).set("state",Json::str(state)));
    if rt.restore.epoch < 2 || req.int_field("epoch")? != rt.restore.epoch as i64
        || req.str_field("risk_domain")? != rt.config.risk_domain.as_str()
        || !rt.stopped || !matches!(rt.send_control,"PARENT_STOP"|"AWAITING_SEND_GRANT")
        || rt.restore.durable_digest.is_none() || rt.restore.diagnostics.is_none()
    { return reply("RECOVERY_SCOPE_BLOCKED"); }
    if rt.gateway_disconnected || rt.backpressure || rt.historical_read_pending
        || journal_admission_blocked(rt) || rt.journal.durable_prefix()!=rt.core().seq()
        || !rt.protection.restart_matched(rt)
    { return reply("WAITING_FOR_ACCOUNT_AND_JOURNAL"); }
    if !rt.economic_restore_complete {
        // Absent offline exports cannot hide any executions if every admitted order
        // is proven unwritten, the account matched, and no responsibility remains.
        let cfg=rt.config.recovery.as_ref().ok_or_else(denied)?;
        if rt.restore.reason!="VENUE_TAPE_NOT_CONFIGURED"
            || rt.restore.durable_prefix!=rt.core().seq()
            || cfg.get("account_witness_sha256").is_some()
            || !["venue_tape","account_witness"].iter().all(|k|cfg.str_field(k)
                .is_ok_and(|p|matches!(Path::new(p).try_exists(),Ok(false))))
            || rt.core().orders().any(|(_,o)|o.state!=myrmeon_core::oms::OrderState::ProvenNotSent)
            || rt.core().pending_installations()!=0 || rt.core().pending_fill_count()!=0
            || rt.core().has_unresolved_settlement()
        { return reply("VENUE_RECONCILIATION_REQUIRED"); }
        let view=responsibility::view(rt,None,None);
        if view.int_field("position_count")?!=0 || view.int_field("order_count")?!=0
            || !view.get("reserved").and_then(Json::as_array).is_some_and(|v|v.is_empty())
        {return reply("OPEN_RESPONSIBILITIES");}
        rt.core_mut().set_stream_epoch(req.uint_field("epoch")?);
        rt.restore.reconciled_in_memory=true;
        rt.restore.restore_complete=true;
        rt.restore.reason="VERIFIED_UNSENT_ACCOUNT_MATCHED".into();
        rt.economic_restore_complete=true;
    }
    if rt.send_control=="PARENT_STOP" {
        let record=jsonutil::load(&rt.config.stop_file)?;
        if let Some((seq,original))=&rt.personal.maintenance {
            if *seq!=rt.core().seq() || original!=&record || rt.core().is_stopped() {
                return reply("STOP_CHANGED");
            }
            let archive=rt.config.stop_file.with_extension(format!("maintenance-{seq}.json"));
            if archive.try_exists().unwrap_or(true) {return reply("STOP_CHANGED");}
            std::fs::rename(&rt.config.stop_file,archive).map_err(|_|denied())?;
            rt.personal.maintenance=None;
        } else {
            if record.str_field("schema")?!="myrmeon-stop-revoke/1"
                || record.str_field("risk_domain")?!=rt.config.risk_domain.as_str()
                || record.int_field("auth_generation")?!=rt.core().auth_generation() as i64
                || record.int_field("economic_stop_sequence")?!=rt.core().seq() as i64
                || Some(record.str_field("reason")?)!=rt.core().stop_reason()
                || !record.str_field("reason")?.starts_with("maintenance-upgrade-")
            {return reply("STOP_REMAINS_ACTIVE");}
            let mono=rt.authority.now();
            let logical=rt.visible_time(&mono,None);
            rt.core_mut().end_personal_maintenance(&logical,&mono)?;
            rt.personal.maintenance=Some((rt.core().seq(),record));
            flush_core_events(rt);
            return reply("WAITING_FOR_ACCOUNT_AND_JOURNAL");
        }
    }
    if rt.config.stop_file.try_exists().unwrap_or(true) || rt.core().is_stopped()
        || !rt.personal.pending.is_empty() || !rt.core().personal_waiting().is_empty()
    {return reply("STOP_REMAINS_ACTIVE");}
    rt.gateway.resume();
    rt.stopped=false;
    rt.send_control="AUTHORIZED";
    capital::refresh_risk_fence(rt);
    write_status(rt);
    reply("READY")
}

pub(super) fn dispatch(rt: &mut Runtime, msg: &Json) -> Result<Json> {
    if !rt.config.personal_order_owner()
        || msg.str_field("principal")? != "private-operator"
    {
        return Err(denied());
    }
    let req = msg.get("request").ok_or_else(denied)?;
    let id = req.str_field("request_id")?;
    if req.str_field("operation")?=="RESUME_ACCOUNT" {return resume(rt,req,id);}
    if !rt.economic_restore_complete {return Err(denied());}
    restore(rt)?;
    let mono = rt.authority.now();
    let logical = rt.visible_time(&mono, None);
    match req.str_field("operation")? {
        "STATUS" => {}
        "CANCEL" => return personal_gateway::cancel(rt, msg),
        "WITHDRAW" => {
            rt.core_mut()
                .withdraw_personal_request(id, &logical, &mono)?;
            flush_core_events(rt);
        }
        op @ ("PREVIEW" | "SUBMIT") => {
            let terms = req.get("terms").ok_or_else(denied)?;
            rt.core().validate_personal_terms(terms)?;
            let digest = Digest::of_json(terms).hex();
            if terms.str_field("request_id")? != id {
                return Err(denied());
            }
            if op == "PREVIEW" {
                return Ok(Json::object()
                    .set("status", Json::str("OK"))
                    .set("request_id", Json::str(id))
                    .set("review_sha256", Json::str(digest)));
            }
            let new = rt.core().personal_terms(id).is_none();
            if new && rt.personal.pending.len() >= 1024 {
                return Err(EconError::Unsupported("REQUEST_QUEUE_FULL"));
            }
            let proof = Json::object()
                .set("request_id", Json::str(id))
                .set("terms_sha256", Json::str(req.str_field("review_sha256")?));
            rt.core_mut()
                .submit_personal_request(terms, &proof, &logical, &mono)?;
            flush_core_events(rt);
            if new {
                rt.personal.pending.push_back(id.to_owned())
            }
        }
        _ => return Err(denied()),
    }
    status(rt, id)
}

fn step(
    rt: &mut Runtime,
    id: &str,
    logical: &LogicalTime,
    mono: &MonoTime,
) -> Result<Option<&'static str>> {
    if rt
        .core()
        .personal_request(id)
        .is_none_or(|j| j.str_field("request") != Ok("WAITING"))
    {
        return Ok(None);
    }
    let terms = rt.core().personal_terms(id).ok_or_else(denied)?.clone();
    if logical.ticks_ns >= rt.core().validate_personal_terms(&terms)? {
        rt.core_mut().expire_personal_request(id, logical, mono)?;
        return Ok(None);
    }
    if rt.stopped || rt.core().is_stopped() {
        return Err(EconError::Unsupported("STOP_EFFECTIVE"));
    }
    if terms.uint_field::<u64>("authorization_generation")? != rt.core().auth_generation()
        || terms.int_field("policy_version")? != 1
    {
        return Err(EconError::Unsupported("AUTHORIZATION_CHANGED"));
    }
    if rt.journal.durable_prefix() < rt.core().personal_sequence(id).ok_or_else(denied)? {
        return Ok(Some("AWAITING_JOURNAL"));
    }
    if !capital::personal_ready(rt) {
        return Ok(Some("AWAITING_ACCOUNT_READY"));
    }
    let book = StrategyId::new("desk-tickets")?;
    let symbol = InstrumentId::new(
        terms
            .get("order")
            .ok_or_else(denied)?
            .str_field("instrument")?,
    )?;
    let before = rt.core().seq();
    let prepared = capital::personal_market::prepare(rt, &terms, &book, logical, mono);
    if rt.core().seq() > before {
        let seq = rt.core().seq();
        rt.personal.registration_seq.insert(symbol.clone(), seq);
    }
    if !prepared? {
        return Ok(Some("AWAITING_MARKET"));
    }
    if rt
        .personal
        .registration_seq
        .get(&symbol)
        .is_some_and(|seq| *seq > rt.journal.durable_prefix())
    {
        return Ok(Some("AWAITING_JOURNAL"));
    }
    if let Some(reason) = rt.protection.personal_restriction(rt, &book, false) {
        if reason.starts_with("AWAITING_") || reason == "ACCOUNT_EVIDENCE_EXPIRED" {
            return Ok(Some(reason));
        }
        return Err(EconError::Unsupported(reason));
    }
    let (price, books, ticket) = match capital::personal_market::quote(rt, &symbol) {
        Ok(x) => x,
        Err(EconError::InvalidInput(s)) => {
            return Ok(Some(match s.as_str() {
                "EXECUTION_BOOK_SOURCE_PENDING" => "EXECUTION_BOOK_SOURCE_PENDING",
                "EXECUTION_BOOK_SESSION_PENDING" => "EXECUTION_BOOK_SESSION_PENDING",
                "EXECUTION_BOOK_CUT_PENDING" => "EXECUTION_BOOK_CUT_PENDING",
                "EXECUTION_BOOK_BASIS_PENDING" => "EXECUTION_BOOK_BASIS_PENDING",
                "EXECUTION_BOOK_CLOSED" => "EXECUTION_BOOK_CLOSED",
                "EXECUTION_BOOK_STALE" => "EXECUTION_BOOK_STALE",
                "EXECUTION_BOOK_INCOMPLETE" => "EXECUTION_BOOK_INCOMPLETE",
                _ => "EXECUTION_BOOK_PENDING",
            }))
        }
        Err(e) => return Err(e),
    };
    if rt.config.spot_instruments.contains_key(symbol.as_str()) {
        rt.core_mut().set_spot_position_mark(&symbol, price);
    }
    if let Some(order) = rt
        .core_mut()
        .admit_personal_request(id, &book, 1, price, &books, logical, mono)?
    {
        if let Some(cut) = books.get(&symbol) {
            rt.diagnostics.append(rt.config.status_file.with_extension("personal-timing.jsonl"),
                &Json::object().set("stage",Json::str("admission"))
                    .set("logical_order_id",Json::str(order.logical_order_id.hex()))
                    .set("book_available_at_ns",Json::int(cut.cut_ref.available_at_ns))
                    .set("book_original_deadline_ns",Json::int(cut.cut_ref.original_deadline_ns))
                    .set("order_created_ns",Json::int(logical.ticks_ns))
                    .set("admitted_mono_ns",Json::int(mono.ticks_ns))
                    .set("order_deadline_mono_ns",Json::int(order.deadline_mono_ns))
                    .set("remaining_at_admission_ns",Json::int(order.deadline_mono_ns.saturating_sub(mono.ticks_ns))));
        }
        if let Err(e) = personal_gateway::enqueue(rt, id, order, ticket) {
            rt.gateway_disconnected = true;
            return Err(e);
        }
    }
    Ok(None)
}

pub(super) fn advance(rt: &mut Runtime) {
    if !rt.config.personal_order_owner() || !rt.economic_restore_complete || restore(rt).is_err() {
        return;
    }
    for _ in 0..rt.personal.pending.len().min(8) {
        let Some(id) = rt.personal.pending.pop_front() else {
            break;
        };
        let mono = rt.authority.now();
        let logical = rt.visible_time(&mono, None);
        let result = step(rt, &id, &logical, &mono);
        flush_core_events(rt);
        match result {
            Ok(Some(reason)) => {
                rt.personal.reasons.insert(id.clone(), reason.to_owned());
                rt.personal.pending.push_back(id);
            }
            other => {
                rt.personal.reasons.remove(&id);
                if let Err(err) = other {
                    let reason = match &err {
                        EconError::Unsupported(s) => *s,
                        EconError::InvalidInput(s)
                            if s.len() <= 96
                                && s.bytes().all(|b| {
                                    b.is_ascii_uppercase() || b == b'_' || b.is_ascii_digit()
                                }) =>
                        {
                            s.as_str()
                        }
                        _ => "PERSONAL_ORDER_INVALID",
                    };
                    if rt
                        .core_mut()
                        .reject_personal_request(&id, reason, &logical, &mono)
                        .is_err()
                    {
                        rt.gateway_disconnected = true;
                    }
                    flush_core_events(rt);
                }
            }
        }
    }
}
