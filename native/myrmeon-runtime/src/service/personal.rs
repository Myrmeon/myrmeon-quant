use super::*;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Queue {
    pending: VecDeque<String>,
    reasons: BTreeMap<String, String>,
    restored: bool,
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

pub(super) fn dispatch(rt: &mut Runtime, msg: &Json) -> Result<Json> {
    if !rt.config.personal_order_owner()
        || msg.str_field("principal")? != "private-operator"
        || !rt.economic_restore_complete
    {
        return Err(denied());
    }
    let req = msg.get("request").ok_or_else(denied)?;
    let id = req.str_field("request_id")?;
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
