//! The bounded model identity portion of a managed Worker's private checkpoint.
use myrmeon_core::error::{EconError, Result};
use myrmeon_core::ids::Digest;
use myrmeon_core::json::Json;
use std::collections::BTreeMap;

pub(super) fn conflict() -> EconError {
    EconError::Conflict { what: "MODEL_ADOPTION_CONFLICT" }
}

pub(super) fn fact_id(fact: &Json) -> Result<String> {
    let mut body = fact.as_object().ok_or_else(conflict)?.clone();
    body.remove("adoption_id");
    Ok(Digest::of_json(&Json::Object(body)).hex())
}

pub(super) fn verified_facts(resume: &Json, manifest: &str, generation: u64) -> Result<()> {
    let Some(rows) = resume.get("model_adoptions") else {
        return if resume.get("adoption_confirmations").is_some() { Err(conflict()) } else { Ok(()) };
    };
    let mut by_instance = BTreeMap::new();
    let head: u64 = resume.uint_field("input_cursor")?;
    for fact in rows.as_array().filter(|rows| !rows.is_empty()).ok_or_else(conflict)? {
        let a: u64 = fact.uint_field("adoption_cursor")?;
        let payload: u64 = fact.uint_field("payload_generation")?;
        if fact.str_field("scope")? != resume.str_field("scope")?
            || fact.str_field("manifest_digest")? != manifest
            || fact.str_field("component")? != "online.candle@2" || fact.str_field("semantic_version")? != "2"
            || a == 0 || a > head || payload == 0 || payload >= generation
            || fact.str_field("adoption_id")? != fact_id(fact)?
            || by_instance.insert(fact.str_field("instance")?, fact).is_some() {
            return Err(conflict());
        }
        for key in ["model_digest", "candidate_id", "batch_digest"] {
            Digest::parse_hex(fact.str_field(key)?)?;
        }
    }
    if let Some(confirmations) = resume.get("adoption_confirmations") {
        for confirmation in confirmations.as_array().ok_or_else(conflict)? {
            let fact = by_instance.remove(confirmation.str_field("instance")?).ok_or_else(conflict)?;
            let d: u64 = confirmation.uint_field("confirmed_input_cursor")?;
            let verified_generation: u64 = confirmation.uint_field("checkpoint_generation")?;
            if confirmation.str_field("adoption_id")? != fact.str_field("adoption_id")?
                || d <= fact.uint_field::<u64>("adoption_cursor")? || d > head
                || verified_generation <= fact.uint_field::<u64>("payload_generation")?
                || verified_generation >= generation {
                return Err(conflict());
            }
            Digest::parse_hex(confirmation.str_field("file_digest")?)?;
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Admissions {
    pub facts: BTreeMap<String, Json>,
    pub confirmations: BTreeMap<String, Json>,
    pub gated_decisions: u64,
    pub gated_actions: u64,
    pub last_gated_cursor: Option<u64>,
}

impl Admissions {
    pub fn metadata(&self, mut resume: Json) -> Json {
        if !self.facts.is_empty() {
            resume = resume.set("model_adoptions", Json::array(self.facts.values().cloned().collect()));
        }
        if !self.confirmations.is_empty() {
            resume = resume.set("adoption_confirmations",
                Json::array(self.confirmations.values().cloned().collect()));
        }
        resume
    }

    pub fn proposal_facts(&self) -> Result<Json> {
        self.facts.iter().map(|(instance, fact)| {
            let confirm = self.confirmations.get(instance).ok_or_else(conflict)?;
            Ok(Json::object().set("instance", Json::str(instance))
                .set("adoption_id", Json::str(fact.str_field("adoption_id")?))
                .set("model_digest", Json::str(fact.str_field("model_digest")?))
                .set("version", Json::int(fact.int_field("version")?))
                .set("adoption_cursor", Json::int(fact.int_field("adoption_cursor")?))
                .set("confirmed_input_cursor", Json::int(confirm.int_field("confirmed_input_cursor")?)))
        }).collect::<Result<Vec<_>>>().map(Json::array)
    }
}
