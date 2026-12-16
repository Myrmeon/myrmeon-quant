//! Recovery of an expired approval that never became an economic owner.
//! The catalogue, not a launcher sentinel or a PID, is authoritative.
use super::*;
use crate::recovery::RecoveryConfig;
use myrmeon_platform::pg::{self, PgConnection};
use std::time::Duration;

pub(super) fn unused(row: &Json, expected: i64, previous: &str) -> Result<()> {
    let slots = slot_list(row)?;
    if row.get("owner") != Some(&Json::Null)
        || !matches!(row.get("live_origin"), None | Some(Json::Null))
        || slots.len() != 1
        || slots[0].bool_field("used") != Ok(false)
        || slots[0].int_field("revision") != Ok(expected)
        || slots[0].str_field("approved_lane_sha256") != Ok(previous)
    {
        return Err(error("LIVE_OWNER_CHANGED_OR_RECOVERY_REQUIRED"));
    }
    Ok(())
}

fn check_stream(service: &Json, domain: &Json, rejected: bool) -> Result<()> {
    let stream = RecoveryConfig::stream_id_for_risk_domain(string(domain, "risk_domain")?);
    let cfg = RecoveryConfig::from_json(
        &jsonutil::object(service, "recovery")?
            .clone()
            .set("stream_id", Json::str(&stream))
            .set("timeline", Json::str(string(service, "timeline")?))
            .set("boot_file", Json::str(string(service, "boot_file")?))
            .set("connect_timeout_ms", Json::int(3000)),
    )?;
    if !cfg
        .pg
        .host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
    {
        return Err(error("LOCAL_JOURNAL_REQUIRED"));
    }
    let unavailable = |_| error("LIVE_OWNER_JOURNAL_UNAVAILABLE");
    let mut conn = PgConnection::connect(&cfg.pg).map_err(unavailable)?;
    conn.set_query_timeout(Duration::from_secs(3))
        .map_err(unavailable)?;
    let key = pg::quote_literal(&stream);
    if rejected {
        let run=pg::quote_literal(string(service,"logical_run")?);
        let domain_id=pg::quote_literal(string(domain,"domain_id")?);
        let rows=conn.simple_query(&format!(
            "SELECT CASE WHEN
              (SELECT array_agg(event_type ORDER BY sequence) = ARRAY['DECISION_REJECTED','STOP_EFFECTIVE']
                 AND bool_and(epoch=1 AND logical_run={run} AND payload->>'domain_id'={domain_id}
                      AND payload->>'type'=event_type AND payload->>'sequence'=sequence::text)
                 AND min(sequence)=1 AND max(sequence)=2 FROM myrmeon_journal.journal_events WHERE stream_id={key})
              AND (SELECT count(*)=1 AND min(epoch)=1 AND min(durable_prefix)=2
                   FROM myrmeon_journal.journal_streams WHERE stream_id={key})
              THEN 'clear' ELSE 'blocked' END"
        )).map_err(unavailable)?;
        return if rows==vec![vec![Some("clear".to_string())]] {Ok(())}
               else {Err(error("LIVE_OWNER_JOURNAL_RECOVERY_REQUIRED"))};
    }
    let rows=conn.simple_query(&format!(
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM myrmeon_journal.journal_events WHERE stream_id={key}) OR
            EXISTS (SELECT 1 FROM myrmeon_journal.journal_streams WHERE stream_id={key} AND durable_prefix<>0)
            THEN 'occupied' ELSE 'empty' END"
    )).map_err(unavailable)?;
    if rows != vec![vec![Some("empty".to_string())]] {
        return Err(error("LIVE_OWNER_JOURNAL_RECOVERY_REQUIRED"));
    }
    Ok(())
}

// An expired legacy one-shot can be retired only after a durable refusal
// and shutdown. The catalogue digest pins the journal and the original policy.
pub(super) fn rejected_only(row:&Json, expected:i64, prior:&str, service:&Json)->Result<()> {
    let fail=||error("LIVE_OWNER_JOURNAL_RECOVERY_REQUIRED");
    let domain=jsonutil::object(service,"domain")?;
    let limits=jsonutil::object(service,"limits")?;
    let risk=jsonutil::object(service,"execution_risk")?;
    let grants=service.get("execution_authorizations").and_then(Json::as_array).ok_or_else(fail)?;
    let slots=slot_list(row)?;
    if Digest::of_json(service).hex()!=prior || slots.len()!=1 || slots[0].bool_field("used")!=Ok(true)
        || slots[0].int_field("revision")!=Ok(expected) || slots[0].str_field("approved_lane_sha256")!=Ok(prior)
        || domain.str_field("product")!=Ok("PREDICTION_CLAIM") || domain.get("spot_instruments").is_some()
        || service.get("series_authority").is_some() || service.get("capital_management").is_some()
        || service.get("inventory").and_then(Json::as_array).is_none_or(|a|!a.is_empty())
        || grants.len()!=1 || grants[0].str_field("strategy_id")!=Ok("single-order")
        || grants[0].get("single_execution").and_then(|v|v.str_field("principal").ok())!=Some("private-operator")
        || !(1..=jsonutil::now_ns()).contains(&grants[0].int_field("expires_at_ns")?)
        || risk.str_field("manual_operator")?!=grants[0].str_field("authorization_ref")?
        || risk.as_object().is_none_or(|o|o.keys().any(|k|!matches!(k.as_str(),"manual_operator"|"account_watch")))
        || limits.as_object().is_none_or(|o|o.len()!=5)
        || limits.str_field("min_order_notional")!=Ok("1") || limits.int_field("max_open_orders")!=Ok(1)
        || limits.int_field("price_band_bps")!=Ok(500)
        || limits.str_field("max_order_notional")?!=limits.str_field("max_in_flight_notional")?
        || limits.str_field("max_order_notional")?!=jsonutil::object(service,"capital")?.str_field("cap")?
        || myrmeon_core::Cash::parse(limits.str_field("max_order_notional")?)? >= myrmeon_core::Cash::parse("1")?
    {return Err(fail());}
    check_stream(service,domain,true)
}

pub(super) fn inspect(store: &Store, account: &str, expected: i64, path: &str) -> Result<Json> {
    if !id(account) {
        return Err(error("INVALID_CREDENTIAL_REFERENCE"));
    }
    let doc = SecretJson(jsonutil::load(std::path::Path::new(path))?);
    let service = &doc.0;
    let catalogue = store.read()?;
    let row = catalogue
        .rows()?
        .get(account)
        .ok_or_else(|| error("CREDENTIAL_ACCOUNT_UNAVAILABLE"))?;
    if revision(row, "revision")? != expected || string(row, "state")? != CONFIGURED {
        return Err(error("STALE_CREDENTIAL_REVISION"));
    }
    let slot = slot_list(row)?
        .iter()
        .find(|s| s.int_field("revision") == Ok(expected))
        .ok_or_else(|| error("CREDENTIAL_ACCOUNT_UNAVAILABLE"))?;
    let previous = string(slot, "approved_lane_sha256")?;
    let state = |s: &str| Json::object().set("state", Json::str(s));
    if Digest::of_json(service).hex() != previous {
        return Ok(state("OTHER"));
    }
    let domain = jsonutil::object(service, "domain")?;
    let reference = Reference::parse(jsonutil::object(service, "venue")?)?
        .ok_or_else(|| error("LIVE_CREDENTIAL_REFERENCE_REQUIRED"))?;
    let binding = jsonutil::object(row, "binding")?;
    if string(service, "mode")? != "LIVE"
        || string(domain, "account")? != account
        || reference.id != account
        || reference.revision != expected
        || string(binding, "environment")? != "LIVE"
        || string(domain, "venue")? != string(binding, "venue")?
        || string(domain, "product")? != string(binding, "product")?
    {
        return Err(error("LIVE_CREDENTIAL_SCOPE_MISMATCH"));
    }
    if unused(row, expected, previous).is_err() {
        if let Ok(_lease)=store.account_lock(account) {
            if rejected_only(row,expected,previous,service).is_ok(){
                return Ok(state("EXPIRED_REJECTED").set("previous_sha256",Json::str(previous)));
            }
        }
        return Ok(state("OWNED"));
    }
    let grants = service
        .get("execution_authorizations")
        .and_then(Json::as_array)
        .ok_or_else(|| error("LIVE_GRANT_REQUIRED"))?;
    if grants.len() != 1
        || service.get("series_authority").is_some()
        || service.get("capital_management").is_some()
        || !(1..=jsonutil::now_ns()).contains(&grants[0].int_field("expires_at_ns")?)
    {
        return Ok(state("RESERVED"));
    }
    let _lease = store.account_lock(account)?;
    check_stream(service, domain,false)?;
    Ok(state("EXPIRED_UNUSED").set("previous_sha256", Json::str(previous)))
}

pub(super) fn replace(
    store: &Store,
    account: &str,
    expected: i64,
    lane: &crate::service::ServiceConfig,
    request: &Json,
    digest: Digest,
    path: &str,
) -> Result<Json> {
    fields(
        request,
        &["service_config", "previous_sha256", "replacement_sha256"],
    )?;
    let [grant] = lane.execution_authorizations.as_slice() else {
        return Err(error("PERSONAL_LANE_REQUIRED"));
    };
    if lane.capital_management
        || !lane
            .execution_risk
            .as_ref()
            .is_some_and(|r| r.str_field("manual_operator") == Ok(grant.authorization_ref.as_str()))
        || string(request, "replacement_sha256")? != digest.hex()
        || lane
            .live_grant_details()
            .as_array()
            .and_then(|rows| rows.first())
            .and_then(|row| row.int_field("expires_at_ns").ok())
            .is_none_or(|expiry| expiry <= jsonutil::now_ns())
    {
        return Err(error("PERSONAL_LANE_REQUIRED"));
    }
    let proof = inspect(store, account, expected, string(request, "service_config")?)?;
    let previous = string(request, "previous_sha256")?;
    if !matches!(proof.str_field("state"),Ok("EXPIRED_UNUSED"|"EXPIRED_REJECTED"))
        || proof.str_field("previous_sha256") != Ok(previous)
    {
        return Err(error("LIVE_OWNER_CHANGED_OR_RECOVERY_REQUIRED"));
    }
    commit_approval(
        store,
        account,
        expected,
        &lane.venue_name,
        lane.product,
        digest,
        true,
        Some((previous,Some(string(request,"service_config")?))),
        Some((path, &lane.risk_domain)),
    )
}
