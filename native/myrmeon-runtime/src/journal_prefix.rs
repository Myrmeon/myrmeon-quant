//! Versioned rolling digest of the Journal's absolute durable history.
//!
//! The Journal admits legacy history once after verifying all its durable bodies.
//! The local admission witness pins that base. Neither the SQL metadata alone nor
//! this witness constitutes an economic checkpoint.

use myrmeon_core::error::{EconError, Result};
use myrmeon_core::event::DomainEvent;
use myrmeon_core::ids::Digest;
use myrmeon_core::json::Json;
use myrmeon_platform::pg::{self, PgConnection, QueryBudget};
use std::fmt::Write;
use std::io::Read;
use std::sync::mpsc;
use std::path::{Path, PathBuf};

const VERSION: u64 = 1;
const WITNESS_SCHEMA: &str = "myrmeon-journal-prefix-admission/1";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Head {
    pub epoch: u64,
    pub sequence: u64,
    pub event_id: Digest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Admission {
    generation: Digest,
    base: Head,
    envelope: Digest,
    digest: Digest,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Chain {
    admission: Admission,
    anchor: replay::Anchor,
    watermark_epoch: u64,
}

fn genesis(stream: &str, generation: Digest) -> Digest {
    Digest::of_json(&Json::object()
        .set("schema", Json::str("myrmeon-journal-prefix-genesis/1"))
        .set("stream_id", Json::str(stream))
        .set("history_generation", Json::str(generation.hex())))
}

fn step_with_envelope(previous: Digest, sequence: u64, envelope: Digest) -> Digest {
    Digest::of_json(&Json::object()
        .set("schema", Json::str("myrmeon-journal-prefix/1"))
        .set("sequence", Json::int(sequence as i64))
        .set("previous", Json::str(previous.hex()))
        .set("envelope", Json::str(envelope.hex())))
}

fn sql_error(error: pg::PgError) -> EconError {
    EconError::InvalidInput(format!("Journal history prefix PostgreSQL: {error}"))
}

fn invalid() -> EconError {
    EconError::Conflict { what: "Journal history prefix evidence differs" }
}

fn read_text(row: &[Option<String>], index: usize) -> Result<&str> {
    row.get(index).and_then(Option::as_deref).ok_or_else(invalid)
}

fn read_uint(row: &[Option<String>], index: usize) -> Result<u64> {
    read_text(row, index)?.parse().map_err(|_| invalid())
}

pub(super) fn ensure_schema(pg: &mut PgConnection) -> Result<()> {
    pg.simple_query(include_str!("../sql/myrmeon-journal-prefix-1.up.sql"))
        .map_err(sql_error)?;
    Ok(())
}

fn read_admission(pg: &mut PgConnection, stream: &str) -> Result<Option<Admission>> {
    let rows = pg.simple_query_bounded(&format!(
        "SELECT chain_version, history_generation, base_epoch, base_prefix, base_event_id, base_envelope_digest, base_prefix_digest
         FROM myrmeon_journal.journal_history WHERE stream_id = {}",
        pg::quote_literal(stream),
    ), QueryBudget::SMALL).map_err(sql_error)?;
    let Some(row) = rows.first() else { return Ok(None) };
    if read_uint(row, 0)? != VERSION {
        return Err(invalid());
    }
    Ok(Some(Admission {
        generation: Digest::parse_hex(read_text(row, 1)?)?,
        base: Head {
            epoch: read_uint(row, 2)?,
            sequence: read_uint(row, 3)?,
            event_id: Digest::parse_hex(read_text(row, 4)?)?,
        },
        envelope: Digest::parse_hex(read_text(row, 5)?)?,
        digest: Digest::parse_hex(read_text(row, 6)?)?,
    }))
}

pub(super) fn witness_path(directory: &Path, stream: &str) -> PathBuf {
    directory.join(format!("journal-prefix-{}.json", Digest::of(stream.as_bytes()).hex()))
}

impl Admission {
    pub(crate) fn witness(self, stream: &str) -> Json {
        let body = Json::object()
            .set("schema", Json::str(WITNESS_SCHEMA))
            .set("stream_id", Json::str(stream))
            .set("history_generation", Json::str(self.generation.hex()))
            .set("base_epoch", Json::int(self.base.epoch as i64))
            .set("base_prefix", Json::int(self.base.sequence as i64))
            .set("base_event_id", Json::str(self.base.event_id.hex()))
            .set("base_envelope_digest", Json::str(self.envelope.hex()))
            .set("base_prefix_digest", Json::str(self.digest.hex()));
        let seal = Digest::of_json(&body);
        body.set("seal", Json::str(seal.hex()))
    }
}

/// The caller owns the same process-local stream slot as appends. The PG transaction
/// lock fences a preceding writer whose commit reply was lost.
pub(super) fn admit(pg: &mut PgConnection, directory: &Path, stream: &str, expected: Head) -> Result<Chain> {
    let path = witness_path(directory, stream);
    pg.simple_query(&super::stream_transaction_start(stream)).map_err(sql_error)?;
    let result = (|| {
        let boundaries = super::load_watermarks(pg, stream)?;
        let observed = boundaries.last().map_or(
            Head { epoch: 0, sequence: 0, event_id: Digest::ZERO },
            |&(epoch, sequence, event_id)| Head { epoch, sequence, event_id },
        );
        if observed != expected {
            return Err(invalid());
        }
        if let Some(admission) = read_admission(pg, stream)? {
            let chain = load_at(pg, directory, stream, admission)?;
            pg.simple_query("COMMIT").map_err(sql_error)?;
            return Ok(chain);
        }
        let generation = Digest::of_json(&Json::array(vec![
            Json::str(WITNESS_SCHEMA), Json::str(stream), Json::int(expected.epoch as i64),
            Json::int(expected.sequence as i64), Json::str(expected.event_id.hex()),
        ]));
        let mut digest = genesis(stream, generation);
        let mut envelope = Digest::ZERO;
        let mut previous = 0;
        let mut event_id = Digest::ZERO;
        let mut base = Head { epoch: 0, sequence: 0, event_id };
        for (epoch, sequence, head_id) in boundaries {
            if sequence < previous || (sequence == previous && head_id != event_id) {
                return Err(invalid());
            }
            if sequence > previous {
                crate::recovery::visit_epoch_event_pages(
                    pg, stream, epoch, previous + 1, sequence, head_id, |_, events| {
                        for event in events {
                            envelope = Digest::of_json(&event.to_json());
                            digest = step_with_envelope(digest, event.sequence, envelope);
                        }
                        Ok(())
                    },
                )?;
                base = Head { epoch, sequence, event_id: head_id };
            }
            previous = sequence;
            event_id = head_id;
        }
        let admission = Admission { generation, base, envelope, digest };
        let literal = pg::quote_literal(stream);
        let digest_sql = pg::quote_literal(&digest.hex());
        pg.simple_query(&format!(
            "INSERT INTO myrmeon_journal.journal_history
             (stream_id, chain_version, history_generation, base_epoch, base_prefix, base_event_id, base_envelope_digest, base_prefix_digest)
             VALUES ({literal}, {VERSION}, {}, {}, {}, {}, {}, {digest_sql});
             UPDATE myrmeon_journal.journal_streams
             SET chain_version={VERSION}, prefix_digest={digest_sql} WHERE stream_id={literal} AND epoch={};",
            pg::quote_literal(&generation.hex()), base.epoch, base.sequence,
            pg::quote_literal(&base.event_id.hex()), pg::quote_literal(&envelope.hex()), expected.epoch,
        )).map_err(sql_error)?;
        // A failed write keeps the PG transaction uncommitted. A crash before commit
        // leaves a local witness without a matching PG generation and cannot create trust.
        let witness = admission.witness(stream);
        if path.try_exists().map_err(|error| EconError::InvalidInput(error.to_string()))? {
            if crate::jsonutil::load(&path)? != witness {
                return Err(invalid());
            }
        } else {
            crate::jsonutil::save_bytes_durable(&path, &witness.canonical_bytes())?;
        }
        pg.simple_query("COMMIT").map_err(sql_error)?;
        Ok(Chain { admission, watermark_epoch: expected.epoch, anchor: replay::Anchor {
            position: crate::recovery::RecoveryAnchor { epoch: base.epoch, sequence: base.sequence, event_id: base.event_id },
            envelope, prefix: digest,
        } })
    })();
    if result.is_err() {
        let _ = pg.simple_query("ROLLBACK");
    }
    result
}

pub(super) fn load(
    pg: &mut PgConnection, directory: &Path, stream: &str,
) -> Result<Option<Chain>> {
    let Some(admission) = read_admission(pg, stream)? else {
        if witness_path(directory, stream).try_exists().map_err(|error| {
            EconError::InvalidInput(format!("Journal history witness: {error}"))
        })? {
            return Err(invalid());
        }
        return Ok(None);
    };
    load_at(pg, directory, stream, admission).map(Some)
}

fn load_at(
    pg: &mut PgConnection, directory: &Path, stream: &str, admission: Admission,
) -> Result<Chain> {
    if crate::jsonutil::load(&witness_path(directory, stream))? != admission.witness(stream) {
        return Err(invalid());
    }
    let anchor = read_head_witness(directory, stream, admission)?.or_else(|| {
        (admission.base.sequence > 0).then_some(replay::Anchor {
            position: crate::recovery::RecoveryAnchor {
                epoch: admission.base.epoch, sequence: admission.base.sequence,
                event_id: admission.base.event_id,
            },
            envelope: admission.envelope,
            prefix: admission.digest,
        })
    });
    let range = replay::visit(
        pg, stream, admission, None, anchor, None, None,
        replay::Limits {
            private_publisher: false,
            events: crate::recovery::DEFAULT_MAX_REPLAY_EVENTS,
            canonical_bytes: myrmeon_core::json::MAX_PERSISTED_ECONOMIC_STATE_BYTES,
        },
        |_| Ok(()),
    )?;
    if range.anchor.position.sequence != range.head.sequence {
        return Err(EconError::Conflict { what: "Journal history tail exceeds startup work budget" });
    }
    Ok(Chain { admission, anchor: range.anchor, watermark_epoch: range.head.epoch })
}

const HEAD_WITNESS: &str = "myrmeon-journal-prefix-head/1";
const HEAD_WITNESS_BYTES: usize = 64 << 10;
pub(super) const WITNESS_STRIDE: u64 = 1024;

fn head_witness_path(directory: &Path, stream: &str) -> PathBuf {
    directory.join(format!("journal-prefix-head-{}.json", Digest::of(stream.as_bytes()).hex()))
}

fn read_head_witness(directory: &Path, stream: &str, admission: Admission) -> Result<Option<replay::Anchor>> {
    let path = head_witness_path(directory, stream);
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(EconError::InvalidInput(format!("Journal head witness open: {error}"))),
    };
    let mut bytes = Vec::new();
    file.take(HEAD_WITNESS_BYTES as u64 + 1).read_to_end(&mut bytes)
        .map_err(|error| EconError::InvalidInput(format!("Journal head witness read: {error}")))?;
    if bytes.len() > HEAD_WITNESS_BYTES { return Err(invalid()); }
    let mut doc = Json::parse(std::str::from_utf8(&bytes).map_err(|_| invalid())?)?;
    let seal = Digest::parse_hex(doc.str_field("seal")?)?;
    let Json::Object(fields) = &mut doc else { return Err(invalid()) };
    fields.remove("seal");
    if Digest::of_json(&doc) != seal || doc.str_field("schema")? != HEAD_WITNESS
        || doc.get("admission") != Some(&admission.witness(stream))
    {
        return Err(invalid());
    }
    let anchor = replay::Anchor::from_json(doc.get("anchor").ok_or_else(invalid)?)?;
    if anchor.position.sequence <= admission.base.sequence {
        return Err(invalid());
    }
    Ok(Some(anchor))
}

#[derive(Clone)]
pub(super) struct HeadPublisher {
    sender: mpsc::SyncSender<(String, Chain)>,
    pub diagnostic_segment: String,
}

impl HeadPublisher {
    pub(super) fn start(directory: PathBuf) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel::<(String, Chain)>(1);
        let diagnostic_segment = format!("{}-{}", std::process::id(), crate::jsonutil::now_ns());
        std::thread::Builder::new().name("journal-prefix-witness".into()).spawn(move || {
            for (stream, chain) in receiver {
                if let Err(error) = chain.save_head(&directory, &stream) {
                    eprintln!("Journal prefix witness publication failed for {stream}: {error}");
                }
            }
        }).map_err(|error| EconError::InvalidInput(format!("Journal prefix witness worker: {error}")))?;
        Ok(Self { sender, diagnostic_segment })
    }

    pub(super) fn publish(&self, stream: &str, chain: Chain) {
        let _ = self.sender.try_send((stream.to_owned(), chain));
    }
}

impl Chain {
    fn save_head(self, directory: &Path, stream: &str) -> Result<()> {
        if self.anchor.position.sequence <= self.admission.base.sequence
            || read_head_witness(directory, stream, self.admission)?
                .is_some_and(|prior| prior.position.sequence >= self.anchor.position.sequence)
        {
            return Ok(());
        }
        let doc = Json::object().set("schema", Json::str(HEAD_WITNESS))
            .set("admission", self.admission.witness(stream))
            .set("anchor", self.anchor.to_json());
        let seal = Digest::of_json(&doc);
        crate::jsonutil::save_durable(&head_witness_path(directory, stream), &doc.set("seal", Json::str(seal.hex())))
    }

    pub(super) fn watermark_sql(self, stream: &str, epoch: u64) -> String {
        format!(
            "UPDATE myrmeon_journal.journal_streams SET chain_version={VERSION}, prefix_digest={}
             WHERE stream_id={} AND epoch={epoch};",
            pg::quote_literal(&self.anchor.prefix.hex()), pg::quote_literal(stream),
        )
    }

    pub(super) fn committed_watermark_sql(self, stream: &str, epoch: u64, durable: u64, digest: &Digest) -> Result<String> {
        if self.anchor.position.sequence != durable || self.anchor.position.event_id != *digest {
            return Err(EconError::Conflict { what: "rolling Journal append did not reach the requested head" });
        }
        Ok(format!(
            "INSERT INTO myrmeon_journal.journal_streams (stream_id,epoch,durable_prefix,durable_digest,updated_at,chain_version,prefix_digest)
             VALUES ({},{epoch},{durable},{},now(),{VERSION},{}) ON CONFLICT (stream_id,epoch) DO UPDATE SET
             durable_prefix=EXCLUDED.durable_prefix, durable_digest=EXCLUDED.durable_digest, updated_at=EXCLUDED.updated_at,
             chain_version=EXCLUDED.chain_version, prefix_digest=EXCLUDED.prefix_digest;",
            pg::quote_literal(stream), pg::quote_literal(&digest.hex()), pg::quote_literal(&self.anchor.prefix.hex())))
    }

    pub(super) fn guard_sql(self, stream: &str, epoch: u64, previous: u64, previous_id: Digest) -> String {
        let literal = pg::quote_literal(stream);
        format!(
            "SELECT 1 / CASE WHEN EXISTS (SELECT 1 FROM myrmeon_journal.journal_history
             WHERE stream_id={literal} AND chain_version={VERSION} AND history_generation={})
             AND EXISTS (SELECT 1 FROM myrmeon_journal.journal_streams WHERE stream_id={literal}
             AND epoch={epoch} AND durable_prefix={previous} AND durable_digest={}
             AND chain_version={VERSION} AND prefix_digest={})
             AND NOT EXISTS (SELECT 1 FROM myrmeon_journal.journal_streams
             WHERE stream_id={literal} AND epoch>{epoch}) THEN 1 ELSE 0 END;",
            pg::quote_literal(&self.admission.generation.hex()),
            pg::quote_literal(&previous_id.hex()), pg::quote_literal(&self.anchor.prefix.hex()),
        )
    }

    pub(super) fn advance_envelope(&mut self, epoch: u64, event: &DomainEvent, envelope: Digest) -> Digest {
        self.watermark_epoch = epoch;
        self.anchor = replay::Anchor {
            position: crate::recovery::RecoveryAnchor { epoch, sequence: event.sequence, event_id: event.event_id },
            envelope, prefix: step_with_envelope(self.anchor.prefix, event.sequence, envelope),
        };
        self.anchor.prefix
    }

    pub(super) fn extend<'a>(
        mut self, stream: &str, epoch: u64, previous: u64, previous_id: Digest,
        events: impl IntoIterator<Item = &'a DomainEvent>,
    ) -> (Self, String) {
        let literal = pg::quote_literal(stream);
        let mut sql = self.guard_sql(stream, epoch, previous, previous_id);
        let mut events = events.into_iter().peekable();
        if events.peek().is_none() {
            return (self, sql);
        }
        sql.push_str("WITH requested(seq, event_id, prefix_digest) AS (VALUES ");
        for (index, event) in events.enumerate() {
            let envelope = Digest::of_json(&event.to_json());
            self.advance_envelope(epoch, event, envelope);
            if index > 0 {
                sql.push(',');
            }
            write!(&mut sql,
                "({}, {}, {})", event.sequence,
                pg::quote_literal(&event.event_id.hex()),
                pg::quote_literal(&self.anchor.prefix.hex()),
            ).expect("write to String");
        }
        write!(&mut sql, "), hashed AS (
            UPDATE myrmeon_journal.journal_events AS stored SET prefix_digest=requested.prefix_digest
            FROM requested WHERE stored.stream_id={literal} AND stored.epoch={epoch}
            AND stored.sequence=requested.seq AND stored.event_id=requested.event_id
            AND stored.prefix_digest IS NULL RETURNING 1)
            SELECT 1 / CASE WHEN (SELECT count(*) FROM hashed) = (SELECT count(*) FROM requested)
            THEN 1 ELSE 0 END;").expect("write to String");
        (self, sql)
    }

    pub(super) fn describe(self, stream: &str, reply: Json) -> Json {
        reply.set("chain_version", Json::int(VERSION as i64))
            .set("history_generation", Json::str(self.admission.generation.hex()))
            .set("base_prefix", Json::int(self.admission.base.sequence as i64))
            .set("history_admission", self.admission.witness(stream))
            .set("watermark_epoch", Json::int(self.watermark_epoch as i64))
            .set("prefix_digest", Json::str(self.anchor.prefix.hex()))
            .set("journal_prefix_anchor", self.anchor.to_json())
    }

    pub(super) fn describe_ack(self, reply: Json) -> Json {
        reply.set("history_generation", Json::str(self.admission.generation.hex()))
            .set("journal_prefix_anchor", self.anchor.to_json())
    }
}

#[path = "journal_prefix_replay.rs"]
pub(crate) mod replay;
