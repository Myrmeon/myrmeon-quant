//! Share the admitted Journal chain with read-only economic recovery.
use super::*;
use crate::recovery::{visit_epoch_event_pages, visit_epoch_event_pages_until, RecoveryAnchor};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Anchor {
    pub position: RecoveryAnchor,
    pub envelope: Digest,
    pub prefix: Digest,
}

impl Anchor {
    pub fn to_json(self) -> Json {
        Json::object()
            .set("epoch", Json::int(self.position.epoch as i64))
            .set("sequence", Json::int(self.position.sequence as i64))
            .set("event_id", Json::str(self.position.event_id.hex()))
            .set("envelope_digest", Json::str(self.envelope.hex()))
            .set("prefix_digest", Json::str(self.prefix.hex()))
    }

    pub fn from_json(value: &Json) -> Result<Self> {
        Ok(Self {
            position: RecoveryAnchor {
                epoch: value.uint_field("epoch")?,
                sequence: value.uint_field("sequence")?,
                event_id: Digest::parse_hex(value.str_field("event_id")?)?,
            },
            envelope: Digest::parse_hex(value.str_field("envelope_digest")?)?,
            prefix: Digest::parse_hex(value.str_field("prefix_digest")?)?,
        })
    }
}

fn admission_anchor(admission: Admission) -> Anchor {
    Anchor {
        position: RecoveryAnchor {
            epoch: admission.base.epoch,
            sequence: admission.base.sequence,
            event_id: admission.base.event_id,
        },
        envelope: admission.envelope,
        prefix: admission.digest,
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pin {
    pub admission: Admission,
    pub head: Head,
    pub prefix: Digest,
    pub anchor: Anchor,
}

impl Pin {
    pub fn admitted_sequence(self) -> u64 { self.admission.base.sequence }

    pub fn generation(self) -> Digest {
        self.admission.generation
    }

    /// The caller reads the reply on its existing authenticated Journal connection.
    pub fn from_journal(stream: &str, reply: &Json) -> Result<Self> {
        if reply.str_field("stream_id")? != stream
            || reply.uint_field::<u64>("chain_version")? != VERSION
        {
            return Err(invalid());
        }
        let witness = reply.get("history_admission").ok_or_else(invalid)?;
        let admission = Admission {
            generation: Digest::parse_hex(witness.str_field("history_generation")?)?,
            base: Head {
                epoch: witness.uint_field("base_epoch")?,
                sequence: witness.uint_field("base_prefix")?,
                event_id: Digest::parse_hex(witness.str_field("base_event_id")?)?,
            },
            envelope: Digest::parse_hex(witness.str_field("base_envelope_digest")?)?,
            digest: Digest::parse_hex(witness.str_field("base_prefix_digest")?)?,
        };
        if &admission.witness(stream) != witness
            || reply.str_field("history_generation")? != admission.generation.hex()
            || reply.uint_field::<u64>("base_prefix")? != admission.base.sequence
        {
            return Err(invalid());
        }
        let pin = Self {
            admission,
            head: Head {
                epoch: reply.uint_field("watermark_epoch")?,
                sequence: reply.uint_field("durable_prefix")?,
                event_id: Digest::parse_hex(reply.str_field("durable_digest")?)?,
            },
            prefix: Digest::parse_hex(reply.str_field("prefix_digest")?)?,
            anchor: Anchor::from_json(reply.get("journal_prefix_anchor").ok_or_else(invalid)?)?,
        };
        if pin.anchor.position.epoch > pin.head.epoch || pin.anchor.position.sequence != pin.head.sequence
            || pin.anchor.position.event_id != pin.head.event_id || pin.anchor.prefix != pin.prefix
        {
            return Err(invalid());
        }
        Ok(pin)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Limits {
    pub events: usize,
    pub canonical_bytes: usize,
    pub private_publisher: bool,
}

pub(crate) struct Range {
    pub anchor: Anchor,
    pub head: Head,
    pub epochs: Vec<u64>,
    pub events: usize,
    pub pages: usize,
    pub canonical_bytes: usize,
}

/// Advance from a locally verified economic anchor or from genesis. The caller owns a
/// read-only repeatable-read transaction and stages every page in a private Core.
/// A recovery pin requires the whole tail. A publisher may stop at an intermediate
/// committed sequence once it has independently checked the legacy admission.
pub(crate) fn visit(
    pg: &mut PgConnection,
    stream: &str,
    admission: Admission,
    expected: Option<Pin>,
    before: Option<Anchor>,
    must_reach: Option<Anchor>,
    publish_through: Option<Anchor>,
    limits: Limits,
    mut apply: impl FnMut(Vec<DomainEvent>) -> Result<()>,
) -> Result<Range> {
    if read_admission(pg, stream)? != Some(admission) {
        return Err(EconError::Conflict {
            what: "Journal history generation changed",
        });
    }
    let admitted = admission_anchor(admission);
    let mut anchor = before.unwrap_or(Anchor {
        position: RecoveryAnchor {
            epoch: 0,
            sequence: 0,
            event_id: Digest::ZERO,
        },
        envelope: Digest::ZERO,
        prefix: genesis(stream, admission.generation),
    });
    let private_chunk = limits.private_publisher && expected.is_none();
    if before.is_some()
        && (anchor.position.sequence == 0 || (!private_chunk && anchor.position.sequence < admitted.position.sequence))
    {
        return Err(invalid());
    }
    if anchor.position.sequence == admitted.position.sequence && anchor != admitted {
        return Err(invalid());
    }
    let literal = pg::quote_literal(stream);
    let rows = pg
        .simple_query_bounded(
            &format!(
                "SELECT epoch, durable_prefix, durable_digest, chain_version, prefix_digest
         FROM myrmeon_journal.journal_streams WHERE stream_id={literal} AND epoch >= {}
         ORDER BY epoch LIMIT {}",
                anchor.position.epoch,
                QueryBudget::RECOVERY_PAGE.max_rows,
            ),
            QueryBudget::RECOVERY_PAGE,
        )
        .map_err(sql_error)?;
    if rows.len() == QueryBudget::RECOVERY_PAGE.max_rows {
        return Err(EconError::LimitExceeded {
            rule: "economic_checkpoint_epoch_rows",
            limit: (QueryBudget::RECOVERY_PAGE.max_rows - 1).to_string(),
            observed: rows.len().to_string(),
        });
    }
    let boundary = |row: &[Option<String>]| -> Result<Head> {
        let value = Head {
            epoch: read_uint(row, 0)?,
            sequence: read_uint(row, 1)?,
            event_id: Digest::parse_hex(read_text(row, 2)?)?,
        };
        if value.epoch == 0 || (value.sequence == 0) != (value.event_id == Digest::ZERO) {
            return Err(invalid());
        }
        Ok(value)
    };
    let head = rows
        .last()
        .map(|row| boundary(row))
        .transpose()?
        .unwrap_or(Head {
            epoch: 0,
            sequence: 0,
            event_id: Digest::ZERO,
        });
    let head_prefix = rows
        .last()
        .map(|row| {
            if read_uint(row, 3)? != VERSION {
                return Err(invalid());
            }
            Digest::parse_hex(read_text(row, 4)?)
        })
        .transpose()?
        .unwrap_or(admitted.prefix);
    if let Some(pin) = expected {
        if pin.admission != admission || pin.head != head || pin.prefix != head_prefix {
            return Err(EconError::Conflict {
                what: "economic recovery PG head differs from the Journal pin",
            });
        }
    }
    if head.sequence < anchor.position.sequence || head.sequence < admitted.position.sequence {
        return Err(invalid());
    }
    if before.is_some() {
        let row = rows.first().ok_or_else(invalid)?;
        let watermark = boundary(row)?;
        if watermark.epoch != anchor.position.epoch || watermark.sequence < anchor.position.sequence
        {
            return Err(invalid());
        }
        visit_epoch_event_pages(
            pg,
            stream,
            anchor.position.epoch,
            anchor.position.sequence,
            anchor.position.sequence,
            anchor.position.event_id,
            |_, events| {
                if Digest::of_json(&events[0].to_json()) != anchor.envelope {
                    return Err(invalid());
                }
                Ok(())
            },
        )?;
        if anchor.position.sequence > admitted.position.sequence {
            let rows = stored_prefixes(
                pg,
                &literal,
                anchor.position.epoch,
                anchor.position.sequence,
                anchor.position.sequence,
            )?;
            if rows.len() != 1 || Digest::parse_hex(read_text(&rows[0], 0)?)? != anchor.prefix {
                return Err(invalid());
            }
        }
    }

    let budget_end = anchor
        .position
        .sequence
        .saturating_add(limits.events as u64);
    let requested = publish_through.map_or(head.sequence, |proof| proof.position.sequence);
    if requested > head.sequence || requested < anchor.position.sequence {
        return Err(EconError::Conflict { what: "Journal PG cannot prove the requested durable publication boundary" });
    }
    let target = requested.min(budget_end);
    if must_reach.is_some_and(|required| {
        required.position.sequence <= anchor.position.sequence || required.position.sequence > target
    }) {
        return Err(EconError::Conflict {
            what: "Journal does not cover the latest sealed checkpoint anchor within the replay budget",
        });
    }
    if ((expected.is_some() || publish_through.is_some()) && target != requested)
        || (!private_chunk && target < admitted.position.sequence)
    {
        return Err(EconError::LimitExceeded {
            rule: "economic_checkpoint_events",
            limit: limits.events.to_string(),
            observed: (requested - anchor.position.sequence).to_string(),
        });
    }
    let mut range = Range {
        anchor,
        head,
        epochs: Vec::new(),
        events: 0,
        pages: 0,
        canonical_bytes: 0,
    };
    let mut byte_limited = false;
    for row in rows {
        let watermark = boundary(&row)?;
        let previous = anchor.position.sequence;
        if watermark.sequence < previous
            || (watermark.sequence == previous && watermark.event_id != anchor.position.event_id)
        {
            return Err(invalid());
        }
        let last = watermark.sequence.min(target);
        if last > previous {
            let final_id = if last == watermark.sequence {
                watermark.event_id
            } else {
                let found = pg
                    .simple_query_bounded(
                        &format!(
                            "SELECT event_id FROM myrmeon_journal.journal_events
                     WHERE stream_id={literal} AND epoch={} AND sequence={last}",
                            watermark.epoch,
                        ),
                        QueryBudget::SMALL,
                    )
                    .map_err(sql_error)?;
                Digest::parse_hex(read_text(found.first().ok_or_else(invalid)?, 0)?)?
            };
            visit_epoch_event_pages_until(
                pg,
                stream,
                watermark.epoch,
                previous + 1,
                last,
                final_id,
                |pg, mut events| {
                    let first = events[0].sequence;
                    let last = events.last().expect("verified nonempty page").sequence;
                    let first_chained = first.max(admitted.position.sequence.saturating_add(1));
                    let hashes = if first_chained <= last {
                        stored_prefixes(pg, &literal, watermark.epoch, first_chained, last)?
                    } else {
                        Vec::new()
                    };
                    if first_chained <= last && hashes.len() as u64 != last - first_chained + 1 {
                        return Err(invalid());
                    }
                    let mut taken = 0;
                    for event in &events {
                        let bytes = event.to_json().canonical_bytes();
                        let used = range.canonical_bytes.saturating_add(bytes.len());
                        if used > limits.canonical_bytes {
                            // Only an unpublished private mirror can yield. An oversized
                            // single event, startup, or a bounded restore still fails.
                            if private_chunk && range.events + taken > 0 {
                                byte_limited = true;
                                break;
                            }
                            return Err(EconError::LimitExceeded {
                                rule: "economic_checkpoint_tail_bytes",
                                limit: limits.canonical_bytes.to_string(),
                                observed: used.to_string(),
                            });
                        }
                        range.canonical_bytes = used;
                        taken += 1;
                        let envelope = Digest::of(&bytes);
                        anchor = Anchor {
                            position: RecoveryAnchor {
                                epoch: watermark.epoch,
                                sequence: event.sequence,
                                event_id: event.event_id,
                            },
                            envelope,
                            prefix: step_with_envelope(anchor.prefix, event.sequence, envelope),
                        };
                        if event.sequence == admitted.position.sequence && anchor != admitted {
                            return Err(invalid());
                        }
                        if must_reach.is_some_and(|required| {
                            event.sequence == required.position.sequence && anchor != required
                        }) {
                            return Err(EconError::Conflict {
                                what: "Journal replay differs from the latest sealed checkpoint anchor",
                            });
                        }
                        if event.sequence >= first_chained {
                            let hash = &hashes[(event.sequence - first_chained) as usize];
                            if Digest::parse_hex(read_text(hash, 0)?)? != anchor.prefix {
                                return Err(invalid());
                            }
                        }
                    }
                    range.pages += 1;
                    if taken > 0 {
                        events.truncate(taken);
                        range.events += taken;
                        apply(events)?;
                    }
                    Ok(!byte_limited)
                },
            )?;
        }
        if byte_limited {
            if range.epochs.last() != Some(&anchor.position.epoch) { range.epochs.push(anchor.position.epoch); }
            break;
        }
        if last == watermark.sequence {
            if let Some(prefix) = row.get(4).and_then(Option::as_deref) {
                if read_uint(&row, 3)? != VERSION || Digest::parse_hex(prefix)? != anchor.prefix {
                    return Err(invalid());
                }
            } else if watermark.sequence > admitted.position.sequence
                || watermark.epoch == head.epoch
            {
                return Err(invalid());
            }
        }
        range.epochs.push(watermark.epoch);
        if last == target && target < head.sequence {
            break;
        }
    }
    if (!byte_limited && anchor.position.sequence != target)
        || publish_through.is_some_and(|proof| (!byte_limited || anchor.position.sequence >= proof.position.sequence) && anchor != proof)
        || expected.is_some_and(|pin| anchor != pin.anchor)
        || (anchor.position.sequence == head.sequence
            && (anchor.position.event_id != head.event_id || anchor.prefix != head_prefix))
    {
        return Err(invalid());
    }
    range.anchor = anchor;
    Ok(range)
}

fn stored_prefixes(
    pg: &mut PgConnection,
    literal: &str,
    epoch: u64,
    first: u64,
    last: u64,
) -> Result<Vec<Vec<Option<String>>>> {
    pg.simple_query_bounded(
        &format!(
            "SELECT prefix_digest FROM myrmeon_journal.journal_events WHERE stream_id={literal}
         AND epoch={epoch} AND sequence BETWEEN {first} AND {last} ORDER BY sequence"
        ),
        QueryBudget::RECOVERY_PAGE,
    )
    .map_err(sql_error)
}
