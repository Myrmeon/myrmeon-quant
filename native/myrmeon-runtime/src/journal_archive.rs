//! Positive Journal evidence for an order missing from the current Core.
#[cfg(test)]
#[path = "journal_archive_pg_tests.rs"]
mod pg_tests;
use super::order_identity::{
    client_key, event_key, read_available_claims, OrderIdentityClaim, OrderIdentityScope,
};
use super::*;
use crate::recovery::{visit_epoch_event_pages, RecoveryAnchor};
use myrmeon_core::event::DomainEventType;
use myrmeon_core::ids::{ClientOrderId, LogicalOrderId};
use myrmeon_core::oms::OrderEntry;
use myrmeon_platform::pg::QueryBudget;

pub(crate) enum ArchivedOrderKey<'a> {
    Order(LogicalOrderId),
    Client(&'a str),
}

fn invalid() -> EconError {
    EconError::Conflict {
        what: "archived order Journal evidence does not verify",
    }
}

fn claim(class: &'static str, key_digest: Digest) -> OrderIdentityClaim {
    OrderIdentityClaim {
        class,
        key_digest,
        payload_digest: None,
    }
}

pub(super) fn is_archive_class(class: &str) -> bool {
    matches!(
        class,
        "ARCHIVED_ORDER" | "ARCHIVED_CLIENT" | "REHYDRATED_ORDER"
    )
}

pub(super) fn is_archive_event(event: &DomainEvent) -> bool {
    event.event_type == DomainEventType::RecoveryObserved
        && matches!(
            event.payload.get("disposition").and_then(Json::as_str),
            Some("ORDER_ARCHIVED" | "ORDER_REHYDRATED")
        )
}

pub(super) fn derive_archive_rows(event: &DomainEvent) -> Result<Vec<DerivedIdentityRow>> {
    if !is_archive_event(event) {
        return Ok(Vec::new());
    }
    let order = decode_order(event)?;
    let id = order.id.hex();
    let client = order.client_order_id.as_str().to_string();
    if event.payload.str_field("disposition")? == "ORDER_ARCHIVED" {
        archive_proof(event, &order)?;
        Ok(vec![
            derived_identity_row(
                "ARCHIVED_ORDER",
                order.id.0,
                event.payload_digest,
                Some(id.clone()),
                Some(id.clone()),
                Some(client.clone()),
                event,
            ),
            derived_identity_row(
                "ARCHIVED_CLIENT",
                client_key(&client),
                event.payload_digest,
                Some(client),
                Some(id),
                None,
                event,
            ),
        ])
    } else {
        if event.payload.str_field("schema")? != "myrmeon-order-rehydrated/1"
            || Digest::parse_hex(event.payload.str_field("decision_key")?)? == Digest::ZERO
        {
            return Err(invalid());
        }
        Ok(vec![derived_identity_row(
            "REHYDRATED_ORDER",
            order.id.0,
            event.payload_digest,
            Some(id.clone()),
            Some(id),
            Some(client),
            event,
        )])
    }
}

fn decode_order(event: &DomainEvent) -> Result<OrderEntry> {
    let value = event.payload.get("order").ok_or_else(invalid)?;
    let order = OrderEntry::from_state_json(value)?;
    if order.to_state_json() != *value
        || event.payload.str_field("order_digest")? != Digest::of_json(value).hex()
        || event.order_ref != Some(order.id)
        || event.attempt_ref.is_some()
        || event.fill_ref.is_some()
        || event.strategy_instance.as_ref() != Some(&order.strategy)
        || event.provenance != "economic-core"
        || event.auth_generation < order.auth_generation
        || !super::order_identity::eligible_order(&order)
    {
        return Err(invalid());
    }
    Ok(order)
}

fn archive_proof<'a>(
    event: &'a DomainEvent,
    order: &OrderEntry,
) -> Result<(&'a Json, prefix::replay::Anchor)> {
    let proof = event.payload.get("checkpoint_proof").ok_or_else(invalid)?;
    let scope = proof.get("scope").ok_or_else(invalid)?;
    let coverage = proof.get("identity_coverage").ok_or_else(invalid)?;
    let anchor = prefix::replay::Anchor::from_json(proof.get("anchor").ok_or_else(invalid)?)?;
    let release_sequence = proof.uint_field::<u64>("release_sequence")?;
    proof.int_field("release_logical_ns")?;
    if event.payload.str_field("schema")? != "myrmeon-order-archive/1"
        || proof.str_field("class")? != "LOCAL_PROVEN_NOT_SENT"
        || proof.str_field("order_id")? != order.id.hex()
        || proof.str_field("order_digest")? != event.payload.str_field("order_digest")?
        || proof.str_field("account")?.is_empty()
        || proof.uint_field::<u64>("generation")? == 0
        || scope.str_field("stream_id")?.strip_prefix("domain:") != Some(event.domain_id.as_str())
        || scope.str_field("risk_domain")? != event.domain_id.as_str()
        || scope.str_field("logical_run")? != event.logical_run.as_str()
        || anchor.position.epoch == 0
        || anchor.position.epoch > event.stream_epoch
        || anchor.position.sequence == 0
        || anchor.position.sequence >= event.sequence
        || release_sequence == 0
        || release_sequence > anchor.position.sequence
        || anchor.position.event_id == Digest::ZERO
        || anchor.envelope == Digest::ZERO
        || anchor.prefix == Digest::ZERO
        || coverage.str_field("schema")? != IDENTITY_INDEX_SCHEMA
        || coverage.str_field("stream_id")? != scope.str_field("stream_id")?
        || coverage.uint_field::<u32>("index_version")? != IDENTITY_INDEX_VERSION
        || coverage.uint_field::<u64>("generation")? == 0
        || coverage.uint_field::<u64>("row_ordinal")? == 0
        || coverage.uint_field::<u64>("coverage_epoch")? != anchor.position.epoch
        || coverage.uint_field::<u64>("coverage_sequence")? != anchor.position.sequence
        || coverage.str_field("coverage_event_id")? != anchor.position.event_id.hex()
        || Digest::parse_hex(coverage.str_field("coverage_chain")?)? == Digest::ZERO
    {
        return Err(invalid());
    }
    for field in [
        "decision_key",
        "origin",
        "proposal_digest",
        "transport_digest",
        "slot_digest",
    ] {
        if Digest::parse_hex(proof.str_field(field)?)? == Digest::ZERO {
            return Err(invalid());
        }
    }
    for field in ["config_digest", "opening_digest"] {
        if Digest::parse_hex(scope.str_field(field)?)? == Digest::ZERO {
            return Err(invalid());
        }
    }
    Ok((proof, anchor))
}

fn read_head(pg: &mut PgConnection, stream: &str) -> Result<(RecoveryAnchor, IdentityIndexState)> {
    let index = read_identity_coverage_row(pg, stream)?.ok_or_else(invalid)?;
    let head = RecoveryAnchor {
        epoch: index.coverage_epoch,
        sequence: index.coverage_sequence,
        event_id: index.coverage_event_id,
    };
    let stream = pg::quote_literal(stream);
    note_identity_sql_statements(1);
    let rows = pg.simple_query_bounded(&format!(
        "SELECT epoch,durable_prefix,durable_digest FROM myrmeon_journal.journal_streams WHERE stream_id={stream} ORDER BY epoch DESC LIMIT 1"
    ), QueryBudget::SMALL).map_err(|error| identity_pg_error("archive durable head", error))?;
    let (epoch, sequence, event_id) = parse_watermark(rows.first().ok_or_else(invalid)?)?;
    if index.index_version != IDENTITY_INDEX_VERSION
        || index.generation == 0
        || index.row_ordinal == 0
        || head.epoch == 0
        || head.epoch > epoch
        || head.sequence == 0
        || head.sequence != sequence
        || head.event_id != event_id
        || index.coverage_chain == Digest::ZERO
    {
        return Err(invalid());
    }
    Ok((head, index))
}

/// The publisher calls inside its verified read snapshot. Absence only means there is
/// no positive archive marker and never authorizes a trade or a historical lookup.
pub(crate) fn was_order_archived(
    pg: &mut PgConnection,
    stream: &str,
    order: LogicalOrderId,
) -> Result<bool> {
    let (head, index) = read_head(pg, stream)?;
    let claims = [
        claim("ARCHIVED_ORDER", order.0),
        claim("REHYDRATED_ORDER", order.0),
    ];
    Ok(!read_available_claims(pg, stream, head, index.row_ordinal, &claims)?.is_empty())
}

/// The caller rechecks current Core absence and responsibility before applying a late
/// fact. An absent or contradictory row here is a failure, never permission to trade.
pub(crate) fn archived_order(
    pg: &mut PgConnection,
    stream: &str,
    key: ArchivedOrderKey<'_>,
) -> Result<Option<(String, OrderEntry)>> {
    pg.simple_query("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .map_err(|error| identity_pg_error("archive read snapshot", error))?;
    let result = archived_order_in_snapshot(pg, stream, key);
    if result.is_err() {
        let _ = pg.simple_query("ROLLBACK");
        return result;
    }
    pg.simple_query("COMMIT")
        .map_err(|error| identity_pg_error("archive read snapshot commit", error))?;
    result
}

fn archived_order_in_snapshot(
    pg: &mut PgConnection,
    stream: &str,
    key: ArchivedOrderKey<'_>,
) -> Result<Option<(String, OrderEntry)>> {
    let (head, index) = read_head(pg, stream)?;
    let initial = match key {
        ArchivedOrderKey::Order(order) => claim("ARCHIVED_ORDER", order.0),
        ArchivedOrderKey::Client(client) => {
            ClientOrderId::from_encoded(client)?;
            claim("ARCHIVED_CLIENT", client_key(client))
        }
    };
    let head_event = claim("EVENT", event_key(head.epoch, head.sequence));
    let mut found =
        read_available_claims(pg, stream, head, index.row_ordinal, &[initial, head_event])?;
    if !found.contains_key(&(head_event.class, head_event.key_digest)) {
        return Err(invalid());
    }
    let archive =
        found
            .remove(&(initial.class, initial.key_digest))
            .ok_or(EconError::Conflict {
                what: "missing positive historical order archive evidence",
            })?;
    let order = decode_order(&archive)?;
    let other = match key {
        ArchivedOrderKey::Order(id) if id == order.id => claim(
            "ARCHIVED_CLIENT",
            client_key(order.client_order_id.as_str()),
        ),
        ArchivedOrderKey::Client(client) if client == order.client_order_id.as_str() => {
            claim("ARCHIVED_ORDER", order.id.0)
        }
        _ => return Err(invalid()),
    };
    let hydrated = claim("REHYDRATED_ORDER", order.id.0);
    let more = read_available_claims(pg, stream, head, index.row_ordinal, &[other, hydrated])?;
    if more
        .get(&(other.class, other.key_digest))
        .map(|event| event.event_id)
        != Some(archive.event_id)
    {
        return Err(invalid());
    }
    if more.contains_key(&(hydrated.class, hydrated.key_digest)) {
        return Err(EconError::Conflict {
            what: "historical order was already rehydrated",
        });
    }
    let (proof, historical) = archive_proof(&archive, &order)?;
    let coverage = proof.get("identity_coverage").ok_or_else(invalid)?;
    let generation = coverage.uint_field::<u64>("generation")?;
    if generation > index.generation {
        return Err(invalid());
    }
    verify_historic_anchor(pg, stream, historical)?;
    let decision_key = proof.str_field("decision_key")?;
    let claims = OrderIdentityClaim::proven_not_sent(
        &order,
        Digest::parse_hex(decision_key)?,
        Digest::parse_hex(proof.str_field("origin")?)?,
        Digest::parse_hex(proof.str_field("proposal_digest")?)?,
        Digest::parse_hex(proof.str_field("transport_digest")?)?,
    );
    let scope = OrderIdentityScope {
        order: &order,
        account: proof.str_field("account")?,
        domain: archive.domain_id.as_str(),
        logical_run: archive.logical_run.as_str(),
    };
    let ordinal = if generation == index.generation {
        coverage
            .uint_field::<u64>("row_ordinal")?
            .min(index.row_ordinal)
    } else {
        index.row_ordinal
    };
    let released = super::order_identity::prove_order_claims(
        pg,
        stream,
        historical.position,
        ordinal,
        &scope,
        &claims,
    )?;
    if released
        != (
            proof.uint_field("release_sequence")?,
            proof.int_field("release_logical_ns")?,
        )
    {
        return Err(invalid());
    }
    Ok(Some((decision_key.to_owned(), order)))
}

fn verify_historic_anchor(
    pg: &mut PgConnection,
    stream: &str,
    anchor: prefix::replay::Anchor,
) -> Result<()> {
    let position = anchor.position;
    note_identity_sql_statements(1);
    visit_epoch_event_pages(
        pg,
        stream,
        position.epoch,
        position.sequence,
        position.sequence,
        position.event_id,
        |_, page| {
            if Digest::of_json(&page[0].to_json()) != anchor.envelope {
                return Err(invalid());
            }
            Ok(())
        },
    )?;
    let literal = pg::quote_literal(stream);
    note_identity_sql_statements(1);
    let rows = pg.simple_query_bounded(&format!(
        "SELECT COALESCE(e.prefix_digest, CASE WHEN h.base_epoch=e.epoch AND h.base_prefix=e.sequence
            AND h.base_event_id=e.event_id AND h.base_envelope_digest={} THEN h.base_prefix_digest END)
         FROM myrmeon_journal.journal_events e JOIN myrmeon_journal.journal_history h USING (stream_id)
         WHERE e.stream_id={literal} AND e.epoch={} AND e.sequence={}",
        pg::quote_literal(&anchor.envelope.hex()), position.epoch, position.sequence), QueryBudget::SMALL)
        .map_err(|error| identity_pg_error("historical archive anchor prefix", error))?;
    if rows
        .first()
        .and_then(|row| row.first())
        .and_then(Option::as_deref)
        != Some(anchor.prefix.hex().as_str())
    {
        return Err(invalid());
    }
    Ok(())
}
